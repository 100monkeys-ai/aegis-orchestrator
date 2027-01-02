use super::*;
use crate::domain::iam::TenantScope;
use crate::domain::seal_session::{CallerAnswer, RefusalNeeds};

tokio::task_local! {
    /// The profiles one call has read, by tenant, person and profile.
    static CALL_PROFILES: std::sync::Mutex<
        std::collections::HashMap<
            (TenantId, Option<String>, uuid::Uuid),
            crate::application::profile_service::ProfileResolution,
        >,
    >;
}

tokio::task_local! {
    /// For a call made on its person's answer: the call's execution and the
    /// connections every profile of its run holds, read when the answer came
    /// (AEGIS ADR-140 D7).
    static HELD_AT_ANSWER: (
        crate::domain::execution::ExecutionId,
        crate::domain::execution::ExecutionContexts,
    );
}

/// `chosen`, the recorded choices of `execution_id`, as a call carries them:
/// in a call made on its person's answer, only what the profiles of that run
/// held when the answer came ([`at_answer`]); in any other call, whole.
pub(super) fn as_held_at_answer(
    execution_id: crate::domain::execution::ExecutionId,
    chosen: crate::domain::execution::ExecutionContexts,
) -> crate::domain::execution::ExecutionContexts {
    let kept = HELD_AT_ANSWER
        .try_with(|(answered, held)| (*answered == execution_id).then(|| chosen.held_to(held)))
        .ok()
        .flatten();
    kept.unwrap_or(chosen)
}

/// Run `call`, made on its person's answer for `execution_id`, with `held`
/// as what the profiles of its run hold now; with `None`, as it is.
pub(super) async fn at_answer<F: std::future::Future>(
    execution_id: crate::domain::execution::ExecutionId,
    held: Option<crate::domain::execution::ExecutionContexts>,
    call: F,
) -> F::Output {
    match held {
        Some(held) => HELD_AT_ANSWER.scope((execution_id, held), call).await,
        None => call.await,
    }
}

/// The tools that start an execution from a call (AEGIS ADR-126, Update of
/// 2026-10-07 (2), clause 3).
const STARTING_TOOLS: [&str; 5] = [
    "aegis.task.execute",
    "aegis.agent.generate",
    "aegis.execute.intent",
    "aegis.workflow.generate",
    "aegis.workflow.run",
];

/// The tools that save an agent or workflow definition, whose `profile`
/// must be one of the saver's own.
const DEFINITION_SAVING_TOOLS: [&str; 4] = [
    "aegis.agent.create",
    "aegis.agent.update",
    "aegis.workflow.create",
    "aegis.workflow.update",
];

/// The `spec.profile` a call's `manifest_yaml` names, if it is one profile
/// id; a manifest that does not parse is left for the tool to refuse.
fn manifest_profile(args: &Value) -> Option<uuid::Uuid> {
    let yaml = args.get("manifest_yaml")?.as_str()?;
    let manifest: Value = serde_yaml::from_str(yaml).ok()?;
    manifest
        .get("spec")?
        .get(crate::domain::execution::PROFILE_INPUT_KEY)?
        .as_str()
        .and_then(|profile| uuid::Uuid::parse_str(profile).ok())
}

/// A call's conversation as the gate and a starting tool each take it
/// (ADR-126, Update of 2026-10-07 (2), clauses 2, 3, 3a, 3b and 3d).
struct CallConversation {
    /// What the gate stores for the call.
    gated: Option<String>,
    /// What a starting tool keeps in the run it starts.
    started: Option<String>,
}

/// What a gated call of a session acting as its person answers beside
/// `approval_pending` (Zaru ADR-0069 D5).
pub(super) const APPROVAL_WAITS_IN_ZARU_WEB: &str =
    "This waits for your answer in Zaru Web, under Approvals.";

/// Why a run's or a conversation's profile refused a governed tool (AEGIS
/// ADR-140 D7; Zaru ADR-0070 D1 (d)).
enum ProfileRefusal {
    /// The profile's list does not admit the tool; for an `aegis.` tool,
    /// what the person is offered to grant it (P1).
    NotAdmitted(Option<Box<crate::domain::aegis_presets::AegisAccess>>),
    /// The profile is not the person's or was deleted.
    Gone,
    /// The profile could not be read; the sentence says why.
    Other(String),
}

/// The direct changes to an agent or a workflow a Zaru chat turn is refused
/// (AEGIS ADR-148, Update of 2026-12-16): in a chat they are made by
/// `aegis.agent.generate` and `aegis.workflow.generate`.
pub(crate) const CHAT_TURN_REFUSED_TOOLS: &[&str] = &[
    "aegis.agent.create",
    "aegis.agent.update",
    "aegis.agent.archive",
    "aegis.agent.unarchive",
    "aegis.agent.promote",
    "aegis.agent.demote",
    "aegis.workflow.create",
    "aegis.workflow.update",
    "aegis.workflow.archive",
    "aegis.workflow.unarchive",
    "aegis.workflow.promote",
    "aegis.workflow.demote",
];

/// The refusal of a call whose execution record could not be read
/// (aegis-architecture ITEM-316): never read as "no record".
const EXECUTION_RECORD_UNREADABLE: &str = "the run's record could not be read";

/// Why a run's issued session (AEGIS ADR-088 §A8) whose run has no record
/// to read is refused (aegis-architecture ITEM-316).
pub(crate) const ISSUED_SESSION_HAS_NO_RUN: &str = "this session's run has no record";

/// The refusal's sentence for [`CHAT_TURN_REFUSED_TOOLS`].
pub(crate) const GENERATE_ONLY_IN_CHAT_SENTENCE: &str = "In a Zaru chat, agents and workflows are created and changed by generation: call aegis.agent.generate or aegis.workflow.generate and say what to build or change.";

impl ProfileRefusal {
    /// The refusal's sentence, a run's or a conversation's.
    fn sentence(&self, in_run: bool) -> String {
        match self {
            Self::NotAdmitted(_) if in_run => crate::domain::execution::PROFILE_NOT_ADMITTED,
            Self::NotAdmitted(_) => crate::domain::execution::PROFILE_NOT_ADMITTED_IN_CONVERSATION,
            Self::Gone => crate::domain::execution::PROFILE_GONE,
            Self::Other(sentence) => sentence,
        }
        .to_string()
    }

    /// What the call is refused with: a tool narrowed away by `profile` is
    /// answered 403 `TOOL_NOT_IN_PROFILE` with the sentence alone and needs
    /// that profile; a gone profile keeps its answer and needs the Profiles
    /// page. The inner loop is shown the refusal as before.
    fn into_error(self, profile: uuid::Uuid, in_run: bool) -> SealSessionError {
        let sentence = self.sentence(in_run);
        match self {
            Self::NotAdmitted(access) => {
                let needs = RefusalNeeds::profile(Some(profile));
                let needs = match access {
                    Some(access) => needs.with_aegis_access(access),
                    None => needs,
                };
                SealSessionError::InvalidArguments(sentence.clone())
                    .answered(CallerAnswer::ToolNotInProfile(sentence).needing(needs))
            }
            Self::Gone => profile_gone(),
            Self::Other(_) => SealSessionError::InvalidArguments(sentence),
        }
    }
}

/// An envelope whose tool is read by its server's own name (Carbon Forge
/// ADR-0198, Update of 2026-10-21, R3 step 1): `<former>.<tool>` reads as
/// `<server>.<tool>` to the session's policy, the gate and the routing;
/// the token, the signature, the arguments and the nonce are the sent
/// envelope's own. With no former names every tool reads as sent.
pub(super) struct FormerNamesEnvelope<'e, E> {
    inner: &'e E,
    tool: Option<String>,
}

impl<'e, E: EnvelopeVerifier> FormerNamesEnvelope<'e, E> {
    pub(super) fn new(
        inner: &'e E,
        former_names: &crate::domain::node_config::FormerNames,
    ) -> Self {
        let tool = inner
            .extract_tool_name()
            .map(|tool| former_names.tool(&tool).into_owned());
        Self { inner, tool }
    }
}

impl<E: EnvelopeVerifier> EnvelopeVerifier for FormerNamesEnvelope<'_, E> {
    fn security_token(&self) -> &crate::domain::secrets::SensitiveString {
        self.inner.security_token()
    }

    fn verify_signature(&self, public_key_bytes: &[u8]) -> Result<(), SealSessionError> {
        self.inner.verify_signature(public_key_bytes)
    }

    fn extract_tool_name(&self) -> Option<String> {
        self.tool.clone()
    }

    fn extract_arguments(&self) -> Option<Value> {
        self.inner.extract_arguments()
    }

    fn replay_nonce(&self) -> String {
        self.inner.replay_nonce()
    }
}

/// The refusal of a workflow's own step whose run's profile, `name` where it
/// can be read, does not list `tool`: which one, and where it is added.
fn step_not_in_profile(tool: &str, name: Option<&str>) -> String {
    let refused = crate::domain::execution::PROFILE_NOT_ADMITTED;
    let profile = match name {
        Some(name) => format!("The profile '{name}'"),
        None => "That profile".to_string(),
    };
    format!(
        "{refused} {profile} does not list {tool}: add it there on the Profiles page in Zaru Web, then run the workflow again."
    )
}

/// The refusal of a profile that is not the person's or was deleted, at a
/// call: its sentence and code as before, needing the Profiles page (Zaru
/// ADR-0070 D1 (d)).
fn profile_gone() -> SealSessionError {
    let shown =
        SealSessionError::InvalidArguments(crate::domain::execution::PROFILE_GONE.to_string());
    let answer = CallerAnswer::InvalidArguments(shown.to_string());
    shown.answered(answer.needing(RefusalNeeds::profile(None)))
}

/// The sentence of the operator gate's refusal (403 `OPERATOR_ONLY`, AEGIS
/// security-audits/014 §5, B): it names the tool.
pub(super) fn operator_only_sentence(tool_name: &str) -> String {
    format!(
        "{tool_name} is an operator-only tool: only an AEGIS operator, or a session under an \
         active operator escalation, may call it."
    )
}

#[allow(clippy::too_many_arguments)]
impl ToolInvocationService {
    /// Bind the `tenant_id` argument of an `aegis.*` tool call to the
    /// authenticated caller's tenant per [`TenantScope`].
    ///
    /// Semantics (ADR-097, ADR-100):
    /// 1. If `args.tenant_id` (or legacy `args.tenant`) is **absent**,
    ///    inject `scope.authenticated_tenant` and return it.
    /// 2. If present and equal to `scope.authenticated_tenant`, accept
    ///    the value and return it.
    /// 3. If present and **different**, reject with
    ///    [`SealSessionError::TenantMismatch`] — **except** when the
    ///    caller is a `ServiceAccount`, which may delegate per ADR-100, or an
    ///    `aegis:admin` under an active operator escalation (AEGIS ADR-129
    ///    D17, the tool-path equivalent of `X-Aegis-Tenant`).
    ///
    /// On acceptance, the canonical `tenant_id` is also written back into
    /// `args` (overwriting any legacy `tenant` key normalization) so that
    /// downstream handlers see a single, authoritative value.
    pub(super) fn enforce_tenant_arg(
        args: &mut Value,
        scope: &TenantScope,
    ) -> Result<TenantId, SealSessionError> {
        let supplied = Self::tenant_named_in(args).map(str::to_string);

        let resolved = match supplied {
            None => scope.authenticated_tenant.clone(),
            Some(raw) => {
                let parsed = TenantId::from_string(&raw).map_err(|e| {
                    SealSessionError::InvalidArguments(format!(
                        "invalid tenant identifier '{raw}': {e}"
                    ))
                })?;
                if parsed == scope.authenticated_tenant
                    || scope.may_delegate()
                    || scope.may_name_tenant_as_admin()
                {
                    parsed
                } else {
                    return Err(SealSessionError::TenantMismatch {
                        authenticated: scope.authenticated_tenant.as_str().to_string(),
                        requested: parsed.as_str().to_string(),
                    });
                }
            }
        };

        if let Value::Object(map) = args {
            map.insert(
                "tenant_id".to_string(),
                Value::String(resolved.as_str().to_string()),
            );
        }

        Ok(resolved)
    }

    /// The tenant a call's arguments name, as [`Self::enforce_tenant_arg`]
    /// reads it; not yet held to the call's scope.
    pub(super) fn tenant_named_in(args: &Value) -> Option<&str> {
        args.get("tenant_id")
            .and_then(Value::as_str)
            .or_else(|| args.get("tenant").and_then(Value::as_str))
    }

    pub fn new(
        seal_session_repo: Arc<dyn SealSessionRepository>,
        security_context_repo: Arc<dyn SecurityContextRepository>,
        seal_middleware: Arc<SealMiddleware>,
        tool_router: Arc<ToolRouter>,
        fsal: Arc<AegisFSAL>,
        volume_registry: NfsVolumeRegistry,
        agent_lifecycle: Arc<dyn AgentLifecycleService>,
        execution_service: Arc<dyn ExecutionService>,
        web_tool_port: Arc<dyn ExternalWebToolPort>,
        event_bus: Arc<EventBus>,
        seal_gateway_url: Option<String>,
    ) -> Self {
        Self {
            seal_session_repo,
            security_context_repo,
            seal_middleware,
            tool_router,
            fsal,
            volume_registry,
            agent_lifecycle,
            execution_service,
            web_tool_port,
            event_bus,
            register_workflow_use_case: None,
            validation_service: None,
            workflow_repository: None,
            inline_specs: None,
            agent_repository: None,
            global_scope_audit: None,
            team_repo: None,
            membership_repo: None,
            workflow_execution_repo: None,
            run_steps: None,
            harness_children: None,
            run_archive: None,
            start_workflow_execution_use_case: None,
            generated_manifests_root: None,
            node_config_path: None,
            seal_gateway_url,
            seal_gateway_operator_token: None,
            seal_gateway_ca: None,
            tool_credentials: None,
            remote_tool_servers: Vec::new(),
            remote_tool_former_names: Default::default(),
            remote_tool_display_names: Default::default(),
            run_tree_server: Default::default(),
            tree_origin: None,
            tree_links: std::sync::OnceLock::new(),
            team_session_access: std::sync::OnceLock::new(),
            tenant_standings: std::sync::OnceLock::new(),
            tree_copies: Default::default(),
            mail_tools: None,
            calendar_tools: None,
            schema_registry: Arc::new(SchemaRegistry::build()),
            workflow_execution_control: None,
            agent_activity: None,
            tool_catalog: None,
            discovery_service: None,
            runtime_registry: None,
            program_runner: None,
            file_operations_service: None,
            user_volume_service: None,
            git_repo_service: None,
            script_service: None,
            edge_dispatcher: None,
            edge_resolver: None,
            edge_fleet_dispatcher: None,
            edge_fleet_cancel: None,
            tool_approval_service: None,
            workload_sessions: None,
            run_profiles: None,
            operator_escalations: None,
            execution_repository: None,
            person_tiers: None,
            goal_service: None,
            schedule_service: None,
            host_state_service: None,
            run_secrets: None,
            secret_writes: None,
            workload_identity: None,
            run_archive_renders: None,
            environment_gate: None,
            step_rooms: None,
            waiting_runs: std::sync::OnceLock::new(),
            provider_state_service: None,
            spoke_service: None,
            ring_service: None,
            enrollment_token_issuer: None,
            edge_groups: None,
            edge_tags: None,
            edge_revoke: None,
            image_generation: None,
            own_server_contexts: std::sync::Mutex::new(std::collections::HashSet::new()),
            node_wide_families: std::sync::Mutex::new(std::collections::HashSet::new()),
            own_listings: Default::default(),
            person_listings: Default::default(),
            mint_attestation_issuer: None,
            unattested_server_logged: Default::default(),
        }
    }

    /// Security contexts that admit a person's, team's, or tenant's own MCP
    /// servers (AEGIS ADR-137 R9, `own_servers: true`).
    pub fn admit_own_servers(&self, name: &str) {
        if let Ok(mut names) = self.own_server_contexts.lock() {
            names.insert(name.to_string());
        }
    }

    /// How long a good own-server listing answers without a dial; tests
    /// set zero to reach the server on each listing.
    #[cfg(test)]
    pub(crate) fn set_own_listing_fresh_for(&self, fresh_for: chrono::Duration) {
        self.own_listings.set_fresh_for(fresh_for);
    }

    pub fn set_own_server_contexts(&self, names: impl IntoIterator<Item = impl Into<String>>) {
        if let Ok(mut set) = self.own_server_contexts.lock() {
            set.clear();
            set.extend(names.into_iter().map(Into::into));
        }
    }

    pub(super) fn admits_own_servers(&self, name: &str) -> bool {
        self.own_server_contexts
            .lock()
            .is_ok_and(|names| names.contains(name))
    }

    /// The security context `tool_name` is evaluated against (AEGIS ADR-137
    /// R9): `security_context` itself, or, for a tool of an own server in a
    /// context that declares `own_servers`, that context with `<name>.*`
    /// added. The invoke route's policy evaluation, the dispatch and every
    /// listing read this one answer, so a tool a listing offers is a tool a
    /// call is admitted to. Which server is the caller's own is not decided
    /// here: a call resolves the caller's binding before anything is dialled
    /// and, with none, is refused with R8's sentence.
    pub(super) fn admitting_own_server<'a>(
        &self,
        security_context: &'a crate::domain::security_context::SecurityContext,
        tool_name: &str,
    ) -> std::borrow::Cow<'a, crate::domain::security_context::SecurityContext> {
        use crate::domain::security_context::Capability;
        let Some(family) = self.own_server_family(tool_name) else {
            return std::borrow::Cow::Borrowed(security_context);
        };
        if !self.admits_own_servers(&security_context.name)
            || security_context.permits_tool_name(tool_name)
        {
            return std::borrow::Cow::Borrowed(security_context);
        }
        let mut admitted = security_context.clone();
        admitted.capabilities.push(Capability {
            tool_pattern: format!("{family}.*"),
            path_allowlist: None,
            command_allowlist: None,
            subcommand_allowlist: None,
            domain_allowlist: None,
            max_response_size: None,
            rate_limit: None,
            max_concurrent: None,
            env_var_denylist: None,
        });
        std::borrow::Cow::Owned(admitted)
    }

    /// Whether `security_context` permits `tool_name` by name, a tool of an
    /// own server as [`Self::admitting_own_server`] admits it.
    pub(super) fn permits_tool(
        &self,
        security_context: &crate::domain::security_context::SecurityContext,
        tool_name: &str,
    ) -> bool {
        let admitted = self.admitting_own_server(security_context, tool_name);
        admitted.permits_tool_name(tool_name)
    }

    /// Which binding of the own server `family` a call uses (AEGIS ADR-137
    /// R8): the one `contexts` chose; of several, the one its `_context`
    /// names, which is taken out of `args` (ADR-132 Update (13) S11e).
    /// `Ok(None)` when nothing was chosen, which leaves it to the person's
    /// newest; never `on_profile`, since a profile's call uses the profile's
    /// connections only (ADR-140 D6). A choice of none is refused.
    async fn chosen_own_server(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        family: &str,
        contexts: &crate::domain::execution::ExecutionContexts,
        on_profile: bool,
        args: &mut Value,
    ) -> Result<Option<crate::domain::credential::CredentialBindingId>, SealSessionError> {
        use crate::domain::execution::{ContextChoice, ServerChoice};
        let picked = match contexts.server(family) {
            ServerChoice::NotGiven if !on_profile => return Ok(None),
            ServerChoice::NotGiven | ServerChoice::None => ContextChoice::None,
            ServerChoice::Bindings(chosen) => {
                let which = if chosen.len() > 1 {
                    args.as_object_mut()
                        .and_then(|map| map.remove(super::gateway::CONTEXT_ARGUMENT))
                } else {
                    None
                };
                self.pick_binding(tenant_id, user_id, family, &chosen, which.as_ref())
                    .await?
            }
        };
        match picked {
            ContextChoice::Binding(id) => Ok(Some(id)),
            ContextChoice::None | ContextChoice::NotGiven => Err(super::gateway::binding_required(
                crate::domain::own_mcp::binding_required_sentence(family),
                None,
            )),
        }
    }

    /// The handover for an own-server call this context admits, or `Ok(None)`
    /// when the tool is not one. No binding is the R8 refusal.
    async fn own_mcp_call(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        security_context: &crate::domain::security_context::SecurityContext,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        tool_name: &str,
        args: &Value,
    ) -> Result<Option<crate::domain::own_mcp::OwnMcpHandover>, SealSessionError> {
        let Some(family) = self.own_server_family(tool_name) else {
            return Ok(None);
        };
        if !self.admits_own_servers(&security_context.name) {
            return Ok(None);
        }
        let chosen = args
            .get("_own_mcp_binding")
            .and_then(Value::as_str)
            .and_then(|text| {
                uuid::Uuid::parse_str(text)
                    .ok()
                    .map(crate::domain::credential::CredentialBindingId)
            });
        let user_id = caller_identity.map(|identity| identity.sub.as_str());
        let Some((user_id, source)) = user_id.zip(self.tool_credentials.as_ref()) else {
            return Err(super::gateway::binding_required(
                crate::domain::own_mcp::binding_required_sentence(family),
                None,
            ));
        };
        match source
            .own_mcp_handover(tenant_id, user_id, family, chosen)
            .await
        {
            Ok(Some(handover)) => Ok(Some(handover)),
            Ok(None) => Err(super::gateway::binding_required(
                crate::domain::own_mcp::binding_required_sentence(family),
                None,
            )),
            Err(e) => Err(super::gateway::own_server_unresolved(tool_name, &e)),
        }
    }

    /// AEGIS ADR-143 I2: the node's image generation models, which
    /// `aegis.image.generate` calls.
    pub fn with_image_generation(
        mut self,
        models: Arc<dyn crate::domain::vision::ImageGenerationModels>,
    ) -> Self {
        self.image_generation = Some(models);
        self
    }

    /// AEGIS ADR-129: re-check and audit the operator escalation of every
    /// session attested under one.
    pub fn with_operator_escalations(
        mut self,
        service: Arc<crate::application::operator_escalation_service::OperatorEscalationService>,
    ) -> Self {
        self.operator_escalations = Some(service);
        self
    }

    /// AEGIS ADR-081, Update of 2026-12-12: read a calling person's tier
    /// from the database, the one place it is decided.
    pub fn with_person_tiers(
        mut self,
        tiers: Arc<dyn crate::application::person_tier::PersonTiers>,
    ) -> Self {
        self.person_tiers = Some(tiers);
        self
    }

    /// The tier a call by `user_id` under `security_context` is held to: the
    /// person's tier (AEGIS ADR-081, Update of 2026-12-12). On a node with
    /// no database to read it from, the security context's tier, else Free.
    pub(super) async fn person_tier(
        &self,
        user_id: &str,
        security_context: &crate::domain::security_context::SecurityContext,
    ) -> Result<crate::domain::iam::ZaruTier, SealSessionError> {
        match &self.person_tiers {
            Some(tiers) => tiers.tier_of(user_id).await.map_err(|e| {
                SealSessionError::InternalError(format!("resolving the caller's tier: {e}"))
            }),
            None => Ok(crate::domain::iam::ZaruTier::from_security_context_name(
                &security_context.name,
            )
            .unwrap_or(crate::domain::iam::ZaruTier::Free)),
        }
    }

    /// AEGIS ADR-129 D17: the execution store the escalated all-tenant
    /// `aegis.task.list` reads.
    pub fn with_execution_repository(
        mut self,
        repository: Arc<dyn crate::domain::repository::ExecutionRepository>,
    ) -> Self {
        self.execution_repository = Some(repository);
        self
    }

    /// AEGIS ADR-164 W5, W6: re-read a workload's binding at every call of
    /// its session.
    pub fn with_workload_sessions(
        mut self,
        sessions: Arc<dyn crate::application::workload_session::WorkloadSessions>,
    ) -> Self {
        self.workload_sessions = Some(sessions);
        self
    }

    /// AEGIS ADR-126: enable the approval gate. A call of a tool the router
    /// marks `requires_approval` then waits for its user's answer.
    pub fn with_tool_approvals(
        mut self,
        service: Arc<crate::application::tool_approval_service::ToolApprovalService>,
    ) -> Self {
        self.tool_approval_service = Some(service);
        self
    }

    /// AEGIS ADR-140: read the profile a run or a conversation's call
    /// carries, at its start's tools and at each call of a governed tool.
    pub fn with_profiles(
        mut self,
        profiles: Arc<dyn crate::application::profile_service::RunProfiles>,
    ) -> Self {
        self.run_profiles = Some(profiles);
        self
    }

    /// The approval gate's service, when enabled (the daemon's
    /// `/v1/tool-approvals` routes answer through it).
    pub fn tool_approvals(
        &self,
    ) -> Option<Arc<crate::application::tool_approval_service::ToolApprovalService>> {
        self.tool_approval_service.clone()
    }

    /// The provider states, when stored (the daemon's
    /// `/v1/provider-read-confirmations` routes answer through them).
    pub fn provider_states(
        &self,
    ) -> Option<Arc<crate::application::provider_state_service::ProviderStateService>> {
        self.provider_state_service.clone()
    }

    /// Authenticate calls to the SEAL gateway's gRPC services with this
    /// operator token source.
    pub fn with_seal_gateway_operator_token(
        mut self,
        source: Arc<crate::infrastructure::seal::operator_token::OperatorTokenSource>,
    ) -> Self {
        self.seal_gateway_operator_token = Some(source);
        self
    }

    /// Verify the SEAL gateway's TLS certificate against the CA in the PEM
    /// file at `path` (`seal_gateway.ca_cert_path`, AEGIS ADR-132 H8).
    /// Without it an `https` gateway is verified against the system's roots.
    /// A file that cannot be read, or holds no certificate, is an error.
    pub fn with_seal_gateway_ca_cert(mut self, path: &Path) -> anyhow::Result<Self> {
        let pem = std::fs::read(path).map_err(|e| {
            anyhow::anyhow!(
                "seal_gateway.ca_cert_path '{}' cannot be read: {e}",
                path.display()
            )
        })?;
        if !String::from_utf8_lossy(&pem).contains("-----BEGIN CERTIFICATE-----") {
            anyhow::bail!(
                "seal_gateway.ca_cert_path '{}' holds no PEM certificate",
                path.display()
            );
        }
        self.seal_gateway_ca = Some(tonic::transport::Certificate::from_pem(pem));
        Ok(self)
    }

    /// Resolve the acting user's credential for a remote tool server's call,
    /// checking the binding's grant to the calling agent or its workflow
    /// where the secret is read (AEGIS ADR-132 H1).
    pub fn with_tool_credentials(
        mut self,
        source: Arc<dyn crate::application::credential_service::ToolCredentialSource>,
    ) -> Self {
        self.tool_credentials = Some(source);
        self
    }

    /// The mail tools, resolving the acting person's mailbox through
    /// `mailboxes`, opening their sessions with the production connector
    /// (TLS and the address guard; AEGIS ADR-125 D4), and saving an
    /// attachment through `files` (its Update of 2026-10-08 (5) clause 31).
    pub fn with_mail_tools(
        mut self,
        mailboxes: Arc<dyn crate::application::credential_service::ToolMailboxSource>,
        files: crate::application::tools::builtin_mail::MailFiles,
    ) -> Self {
        self.mail_tools = Some(Arc::new(
            crate::application::tools::builtin_mail::MailTools::new(mailboxes).with_files(files),
        ));
        self
    }

    /// The mail tools over another connector (tests: a plaintext one to
    /// loopback stand-ins).
    pub fn with_mail_tools_over(
        mut self,
        mailboxes: Arc<dyn crate::application::credential_service::ToolMailboxSource>,
        connector: Arc<dyn crate::infrastructure::mail::MailConnector>,
    ) -> Self {
        self.mail_tools = Some(Arc::new(
            crate::application::tools::builtin_mail::MailTools::with_connector(
                mailboxes, connector,
            ),
        ));
        self
    }

    /// Mail tools built by the caller (tests: over loopback stand-ins of the
    /// mail servers and the Gmail API, with a file service on a scratch
    /// directory).
    pub fn with_built_mail_tools(
        mut self,
        tools: crate::application::tools::builtin_mail::MailTools,
    ) -> Self {
        self.mail_tools = Some(Arc::new(tools));
        self
    }

    /// The calendar tools, resolving the acting person's calendar account
    /// through `accounts` and sending their requests over `https` with no
    /// redirect followed (AEGIS ADR-138 K1, K6).
    pub fn with_calendar_tools(
        self,
        accounts: Arc<dyn crate::application::credential_service::ToolCalendarSource>,
    ) -> Self {
        self.with_calendar_tools_over(
            accounts,
            Arc::new(crate::infrastructure::calendar::ReqwestTransport::new()),
        )
    }

    /// The calendar tools over another transport (tests: one that sends
    /// every request to a loopback stand-in).
    pub fn with_calendar_tools_over(
        mut self,
        accounts: Arc<dyn crate::application::credential_service::ToolCalendarSource>,
        transport: Arc<dyn crate::infrastructure::calendar::CalDavTransport>,
    ) -> Self {
        self.calendar_tools = Some(Arc::new(
            crate::application::tools::builtin_calendar::CalendarTools::with_transport(
                accounts, transport,
            ),
        ));
        self
    }

    /// The remote MCP servers registered with the SEAL gateway, by name (the
    /// gateway's `spec.mcp_servers[].name`). A tool named `<server>.<tool>`
    /// of one of them is called with `InvokeTool`, carrying the acting
    /// user's credential for the binding whose provider is the server's
    /// name (AEGIS ADR-132 H1, H4).
    pub fn with_remote_tool_servers(mut self, names: Vec<String>) -> Self {
        self.remote_tool_servers = names;
        self
    }

    /// The remote servers' former names (Carbon Forge ADR-0198, Update of
    /// 2026-10-21, R3 step 1): a call of `<former>.<tool>` is routed as
    /// `<server>.<tool>`, a contexts key `<former>` chooses for the server,
    /// and a manifest, a profile or a policy naming a former name is read
    /// as naming the server; every listing and refusal names the server's
    /// own name.
    pub fn with_remote_tool_former_names(
        mut self,
        former_names: crate::domain::node_config::FormerNames,
    ) -> Self {
        self.remote_tool_former_names = former_names;
        self
    }

    /// The remote server a run's tree lives on, by its own name (AEGIS
    /// ADR-147), as `spec.trees.server` names it.
    pub fn with_run_tree_server(mut self, server: impl Into<String>) -> Self {
        self.run_tree_server = crate::domain::run_tree::RunTreeServer::Server(server.into());
        self
    }

    /// Read the signed links of a tree's listing through `links` (AEGIS
    /// ADR-147 Update `tree-by-signed-links-2026-12-23`). Set once.
    pub fn set_tree_links(&self, links: super::tree_links::TreeLinks) {
        // OnceLock ignores a second set; the node's are set at startup.
        let _ = self.tree_links.set(links);
    }

    /// Read a switched-team session's team access through `access` at each
    /// of its calls (ADR-111; ADR-081, Update of 2026-12-13): the request
    /// path's own answers. Set once.
    pub fn set_team_session_access(
        &self,
        access: Arc<dyn crate::application::request_context_cache::TeamSessionAccess>,
    ) {
        // OnceLock ignores a second set; the node's is set at startup.
        let _ = self.team_session_access.set(access);
    }

    /// Read each session's tenant through `standings` at each of its calls
    /// (ADR-073 §6): the request path's own answers. Set once.
    pub fn set_tenant_standings(
        &self,
        standings: crate::application::tenant_standing::TenantStandings,
    ) {
        // OnceLock ignores a second set; the node's is set at startup.
        let _ = self.tenant_standings.set(standings);
    }

    /// `spec.trees` as the node configures it (AEGIS ADR-147), resolved
    /// against `gateway`'s remote servers by
    /// [`crate::domain::run_tree::RunTreeServer::resolve`]: a
    /// `spec.trees.server` naming no entry is refused with the reason, so
    /// the daemon does not start with it. Unset, the server grounded with
    /// `cortex.ground` is the tree server when exactly one is; otherwise a
    /// tree call is refused at use, and the node starts.
    pub fn with_trees_config(
        mut self,
        trees: Option<&crate::domain::node_config::TreesConfig>,
        gateway: Option<&crate::domain::node_config::SealGatewayConfig>,
    ) -> anyhow::Result<Self> {
        self.tree_origin = trees.and_then(|trees| trees.origin.clone());
        let blob_hosts = trees.map_or(&[][..], |trees| trees.blob_hosts.as_slice());
        if !blob_hosts.is_empty() {
            let reader =
                super::tree_links::HttpLinkedBlobReader::new().map_err(anyhow::Error::msg)?;
            let links = super::tree_links::TreeLinks::new(blob_hosts, Arc::new(reader))
                .map_err(anyhow::Error::msg)?;
            let links = match trees.and_then(|trees| trees.files_at_once) {
                Some(files) => links.at_once(files.get(), super::tree_links::TREE_BYTES_AT_ONCE),
                None => links,
            };
            self.set_tree_links(links);
        }
        self.run_tree_server = crate::domain::run_tree::RunTreeServer::of_config(trees, gateway)?;
        match &self.run_tree_server {
            crate::domain::run_tree::RunTreeServer::Server(server) => {
                tracing::info!(server = %server, "workflow runs' trees live on this remote server");
            }
            crate::domain::run_tree::RunTreeServer::Unresolved(sentence) => {
                tracing::info!(reason = %sentence, "no remote server for workflow trees; a run naming a tree is refused");
            }
        }
        Ok(self)
    }

    /// The SEAL gateway's part of the service as the node configures it
    /// (AEGIS ADR-132 H1, H4, H8), the one way the daemon wires it:
    /// `seal_gateway.ca_cert_path`'s CA, `seal_gateway.remote_servers`'
    /// names, and `credentials`, the source each remote tool call resolves
    /// the acting user's credential through. The gateway's address is the
    /// one [`Self::new`] was given.
    ///
    /// With no `seal_gateway` (`None`) nothing changes: no CA, no remote
    /// server, no credential source, so a tool no builtin serves is
    /// answered as not found and nothing dials. A CA file that cannot be
    /// read, a server name the gateway could not register, or remote
    /// servers on a node with no credential store are refused with the
    /// reason, so the daemon does not start with them.
    pub fn with_seal_gateway_config(
        self,
        gateway: Option<&crate::domain::node_config::SealGatewayConfig>,
        credentials: Option<Arc<dyn crate::application::credential_service::ToolCredentialSource>>,
    ) -> anyhow::Result<Self> {
        let Some(gateway) = gateway else {
            return Ok(self);
        };
        let names = gateway.remote_server_names()?;
        let entries = gateway.remote_server_entries()?;
        let mut service = match &gateway.ca_cert_path {
            Some(ca) => self.with_seal_gateway_ca_cert(ca)?,
            None => self,
        };
        if names.is_empty() {
            return Ok(service);
        }
        let Some(credentials) = credentials else {
            anyhow::bail!(
                "seal_gateway.remote_servers names {names:?}, but this node has no credential \
                 store (no database) to resolve a person's credential from"
            );
        };
        if !service.gateway_channel_is_confidential() {
            tracing::warn!(
                remote_servers = ?names,
                "seal_gateway.url is not an https address: every call of a remote server's tool \
                 is refused CREDENTIAL_CHANNEL_NOT_CONFIDENTIAL and none of their tools is listed"
            );
        }
        service.remote_tool_display_names = entries
            .iter()
            .filter_map(|entry| {
                entry
                    .display_name
                    .clone()
                    .map(|display| (entry.name.clone(), display))
            })
            .collect();
        service.run_tree_server = crate::domain::run_tree::RunTreeServer::resolve(None, &entries)
            .map_err(anyhow::Error::msg)?;
        service = service
            .with_remote_tool_servers(names)
            .with_remote_tool_former_names(gateway.former_names())
            .with_tool_credentials(credentials);
        Ok(service)
    }

    /// ADR-117: enable the four-step edge dispatch pre-routing hook.
    pub fn with_edge_router(
        mut self,
        dispatcher: Arc<crate::application::edge::dispatch_to_edge::DispatchToEdgeService>,
        resolver: Arc<crate::application::edge::fleet::EdgeFleetResolver>,
        fleet_dispatcher: Arc<crate::application::edge::fleet::dispatcher::FleetDispatcher>,
        fleet_cancel: Arc<crate::application::edge::fleet::CancelFleetService>,
    ) -> Self {
        self.edge_dispatcher = Some(dispatcher);
        self.edge_resolver = Some(resolver);
        self.edge_fleet_dispatcher = Some(fleet_dispatcher);
        self.edge_fleet_cancel = Some(fleet_cancel);
        self
    }

    /// Enables built-in workflow authoring tools that require registration and semantic validation.
    pub fn with_workflow_authoring(
        mut self,
        register_workflow_use_case: Arc<dyn RegisterWorkflowUseCase>,
        validation_service: Arc<ValidationService>,
    ) -> Self {
        self.register_workflow_use_case = Some(register_workflow_use_case);
        self.validation_service = Some(validation_service);
        self
    }

    /// An inline spec's registration, the receipts of idempotency keys, and
    /// Zaru's web origin, for `aegis.workflow.run` (AEGIS ADR-173 U1 to U4).
    pub fn with_inline_specs(
        mut self,
        ephemeral: Arc<dyn crate::application::stimulus_router::EphemeralWorkflowVersions>,
        receipts: Arc<dyn crate::application::stimulus_router::StimulusReceipts>,
        web_origin: Option<String>,
    ) -> Self {
        self.inline_specs = Some(InlineSpecs {
            ephemeral,
            receipts,
            web_origin,
        });
        self
    }

    pub fn with_workflow_repository(
        mut self,
        workflow_repository: Arc<dyn crate::domain::repository::WorkflowRepository>,
    ) -> Self {
        self.workflow_repository = Some(workflow_repository);
        self
    }

    /// The agents `aegis.agent.promote` and `demote` change the scope of.
    pub fn with_agent_repository(
        mut self,
        agent_repository: Arc<dyn crate::domain::repository::AgentRepository>,
    ) -> Self {
        self.agent_repository = Some(agent_repository);
        self
    }

    /// Record every change `aegis.workflow.promote` and `demote` make to or
    /// from global in `sink` (AEGIS security-audits/020).
    pub fn with_global_scope_audit(
        mut self,
        sink: Arc<dyn crate::domain::global_scope::GlobalScopeAuditSink>,
    ) -> Self {
        self.global_scope_audit = Some(sink);
        self
    }

    /// The team and membership stores, so an approved registration card in
    /// a team's workspace registers only on an owner's or admin's approval.
    pub fn with_teams(
        mut self,
        teams: Arc<dyn crate::domain::team::TeamRepository>,
        memberships: Arc<dyn crate::domain::team::MembershipRepository>,
    ) -> Self {
        self.team_repo = Some(teams);
        self.membership_repo = Some(memberships);
        self
    }

    /// Attach a `WorkflowExecutionRepository` to enable `aegis.workflow.logs`
    /// and `aegis.task.logs`.
    pub fn with_workflow_execution_repo(
        mut self,
        repo: Arc<dyn crate::domain::repository::WorkflowExecutionRepository>,
    ) -> Self {
        self.workflow_execution_repo = Some(repo);
        self
    }

    /// Attach the reader of a run's steps and their output.
    pub fn with_run_steps(
        mut self,
        reader: Arc<crate::application::run_steps::RunStepsReader>,
    ) -> Self {
        self.run_steps = Some(reader);
        self
    }

    pub fn with_workflow_execution(
        mut self,
        use_case: Arc<dyn StartWorkflowExecutionUseCase>,
    ) -> Self {
        self.start_workflow_execution_use_case = Some(use_case);
        self
    }

    /// Enables persistence of generated manifests to local disk.
    pub fn with_generated_manifests_root(mut self, root: PathBuf) -> Self {
        self.generated_manifests_root = Some(root);
        self
    }

    pub fn with_node_config_path(mut self, path: Option<PathBuf>) -> Self {
        self.node_config_path = path;
        self
    }

    /// Attach a `WorkflowExecutionControlPort` to enable `aegis.workflow.cancel`,
    /// `aegis.workflow.signal`, and `aegis.workflow.remove`.
    pub fn with_workflow_execution_control(
        mut self,
        port: Arc<dyn WorkflowExecutionControlPort>,
    ) -> Self {
        self.workflow_execution_control = Some(port);
        self
    }

    /// Attach an `AgentActivityPort` to enable `aegis.agent.logs`.
    pub fn with_agent_activity(mut self, port: Arc<dyn AgentActivityPort>) -> Self {
        self.agent_activity = Some(port);
        self
    }

    /// Attach a `StandardToolCatalog` to enable `aegis.tools.list` and `aegis.tools.search`.
    pub fn with_tool_catalog(mut self, catalog: Arc<StandardToolCatalog>) -> Self {
        self.tool_catalog = Some(catalog);
        self
    }

    /// Attach a `DiscoveryService` for semantic search over agents and workflows (ADR-075).
    pub fn with_discovery_service(
        mut self,
        svc: Arc<dyn crate::application::discovery_service::DiscoveryService>,
    ) -> Self {
        self.discovery_service = Some(svc);
        self
    }

    /// Attach a `StandardRuntimeRegistry` to enable `aegis.runtime.list`.
    pub fn with_runtime_registry(
        mut self,
        registry: Arc<crate::domain::runtime_registry::StandardRuntimeRegistry>,
    ) -> Self {
        self.runtime_registry = Some(registry);
        self
    }

    /// Attach a `FileOperationsService` to enable `aegis.execution.file`.
    pub fn with_file_operations_service(
        mut self,
        svc: Arc<crate::application::file_operations_service::FileOperationsService>,
    ) -> Self {
        self.file_operations_service = Some(svc);
        self
    }

    /// Attach a `UserVolumeService` to enable `aegis.volume.*` tools.
    pub fn with_user_volume_service(
        mut self,
        svc: Arc<crate::application::user_volume_service::UserVolumeService>,
    ) -> Self {
        self.user_volume_service = Some(svc);
        self
    }

    /// Attach a `GitRepoService` to enable `aegis.git.*` tools.
    pub fn with_git_repo_service(
        mut self,
        svc: Arc<crate::application::git_repo_service::GitRepoService>,
    ) -> Self {
        self.git_repo_service = Some(svc);
        self
    }

    /// Attach a `ScriptService` to enable `aegis.script.*` tools.
    pub fn with_script_service(
        mut self,
        svc: Arc<crate::application::script_service::ScriptService>,
    ) -> Self {
        self.script_service = Some(svc);
        self
    }

    /// Return the `max_concurrent` limit for `cmd.run` from the first matching
    /// `Capability` in the named `SecurityContext`, if any.
    pub async fn get_cmd_run_max_concurrent(
        &self,
        _tenant_id: &TenantId,
        security_context_name: &str,
    ) -> anyhow::Result<Option<u32>> {
        let ctx = self
            .security_context_repo
            .find_by_name(security_context_name)
            .await?;
        Ok(ctx.and_then(|c| {
            c.capabilities
                .into_iter()
                .find(|cap| cap.matches_tool_name("cmd.run"))
                .and_then(|cap| cap.max_concurrent)
        }))
    }

    /// The record of `execution_id`, `None` when the execution has none. A
    /// read that fails is refused, never read as "no record", so nothing a
    /// run's record bounds is decided without it (aegis-architecture
    /// ITEM-316).
    pub(super) async fn execution_record(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> Result<Option<crate::domain::execution::Execution>, SealSessionError> {
        self.execution_service
            .find_execution_unscoped(execution_id)
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!("{EXECUTION_RECORD_UNREADABLE}: {e}"))
            })
    }

    /// SEAL envelope-based tool invocation (Path 1).
    /// Verifies the SEAL envelope, validates tool input contracts, then delegates
    /// to `dispatch_tool_core` for unified tool dispatch.
    pub async fn invoke_tool(
        &self,
        envelope: &(impl EnvelopeVerifier + Send + Sync),
    ) -> Result<Value, SealSessionError> {
        self.invoke_tool_with_meta(envelope, None).await
    }

    /// [`Self::invoke_tool`] with the payload's `params._meta`, as the invoke
    /// route reads it from the signed payload. Its `contexts`
    /// (`{"<server>": "<binding id>" | null}`) is a conversation's choice of
    /// a binding per remote server (AEGIS ADR-132 S7): it chooses the
    /// credential of a remote tool call only when the session's execution
    /// has no record, and it never reaches the remote server. Any other
    /// shape is refused before anything runs.
    pub async fn invoke_tool_with_meta(
        &self,
        envelope: &(impl EnvelopeVerifier + Send + Sync),
        meta: Option<&Value>,
    ) -> Result<Value, SealSessionError> {
        // A profile is read once per call (AEGIS ADR-152: from a member
        // each read of its owner's bindings is several WAN round trips).
        CALL_PROFILES
            .scope(
                std::sync::Mutex::default(),
                self.invoke_tool_with_meta_once(envelope, meta, false),
            )
            .await
    }

    /// [`Self::invoke_tool_with_meta`] for a call at the action's own REST
    /// route, which is where a page's action comes. Only the route says so:
    /// nothing in the call does.
    pub async fn invoke_at_route(
        &self,
        envelope: &(impl EnvelopeVerifier + Send + Sync),
        meta: Option<&Value>,
    ) -> Result<Value, SealSessionError> {
        CALL_PROFILES
            .scope(
                std::sync::Mutex::default(),
                self.invoke_tool_with_meta_once(envelope, meta, true),
            )
            .await
    }

    async fn invoke_tool_with_meta_once(
        &self,
        envelope: &(impl EnvelopeVerifier + Send + Sync),
        meta: Option<&Value>,
        at_route: bool,
    ) -> Result<Value, SealSessionError> {
        // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1: a tool of
        // a former server name is evaluated, gated and routed as its
        // server's own; the signed payload is verified as sent.
        let envelope = &FormerNamesEnvelope::new(envelope, &self.remote_tool_former_names);
        // 1. Look up the active session by the opaque security_token string.
        let mut session = self
            .seal_session_repo
            .find_active_by_security_token(envelope.security_token())
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!("session repository lookup failed: {}", e))
            })?
            .ok_or(SealSessionError::SessionInactive(
                crate::domain::seal_session::SessionStatus::Expired,
            ))?;

        let agent_id = session.agent_id;
        let execution_id = session.execution_id;

        // 1a. AEGIS ADR-088 §A8 (aegis-architecture ITEM-316): a run's issued
        // session is its run's own. With no record of the run to read, its
        // call is refused before anything runs.
        let issued = matches!(
            session.attested_by,
            crate::domain::seal_session::AttestingCredential::Issued
        );
        let person_without_workload = session.user_id.is_some() && session.workload.is_none();
        // A record that cannot be read refuses the call (ITEM-316).
        let run = if issued || session.workload.is_none() {
            self.execution_record(execution_id).await?
        } else {
            None
        };
        let has_record = run.is_some();
        let run_ended = run.as_ref().is_some_and(|run| run.is_completed());
        if issued && !has_record {
            return Err(SealSessionError::SessionInactive(
                crate::domain::seal_session::SessionStatus::Revoked {
                    reason: ISSUED_SESSION_HAS_NO_RUN.to_string(),
                },
            ));
        }

        // 1a2. AEGIS ADR-164 W9: a call of a run's own session acts for the
        // workload the run is recorded as, as its inner loop's calls do.
        // Another person's session on the run stays that person's.
        let run_workload = run
            .as_ref()
            .filter(|run| session.workload.is_none() && run.tenant_id == session.tenant_id)
            .filter(|run| session.user_id.is_none() || session.user_id == run.initiating_user_sub)
            .and_then(|run| {
                let workload = run.workload_initiator.clone()?;
                let sub = run
                    .initiating_user_sub
                    .clone()
                    .unwrap_or_else(|| workload.subject(&run.tenant_id));
                Some((sub, workload))
            });

        // 1b. Zaru ADR-0069: a session acting as its person, with no
        // execution record (a remote MCP client on the person's key, or a
        // conversation), calls what the person connected.
        // A workload's session has a subject but no person (AEGIS ADR-164
        // W6): it never acts as one.
        let acts_as_person = person_without_workload && !has_record;
        // 1c. D7: under an operator escalation the escalation changes the
        // role, not the person's reach. A tool the operator's context does
        // not admit is evaluated against the person's plan context, for this
        // call only; the session's own record is unchanged.
        if acts_as_person && session.operator_escalation.is_some() {
            if let Some(tool) = envelope.extract_tool_name() {
                if !self.permits_tool(&session.security_context, &tool) {
                    let plan = self.escalated_plan(session.zaru_tier.as_deref()).await?;
                    if let Some(plan) = plan.filter(|plan| self.permits_tool(plan, &tool)) {
                        session.security_context = plan;
                    }
                }
            }
        }
        // 1d. AEGIS ADR-137 R9 (issue 471): a tool of an own server is
        // evaluated against the context `own_servers` admits it in, as the
        // listing that offered it was, for this call only; the session's own
        // record is unchanged.
        if let Some(tool) = envelope.extract_tool_name() {
            let admitted = match self.admitting_own_server(&session.security_context, &tool) {
                std::borrow::Cow::Owned(admitted) => Some(admitted),
                std::borrow::Cow::Borrowed(_) => None,
            };
            if let Some(admitted) = admitted {
                session.security_context = admitted;
            }
        }

        // 2. Middleware verifies signature and evaluates against SecurityContext
        let args = self
            .seal_middleware
            .verify_and_unwrap(&mut session, envelope)
            .await?;
        let tool_name = envelope
            .extract_tool_name()
            .ok_or(SealSessionError::MalformedPayload(
                "missing tool name".to_string(),
            ))?;

        // 2b2. AEGIS ADR-132 S7: the conversation's choices, refused before
        // anything runs when malformed.
        let call_contexts = match meta {
            Some(meta) => match super::context_args::parse_contexts(meta)? {
                Some(choices) => Some(crate::domain::execution::ExecutionContexts::from_value(
                    Some(&Value::Object(self.resolve_former_contexts(choices)?)),
                )),
                None => None,
            },
            None => None,
        };
        // 2b3. AEGIS ADR-126, Update of 2026-10-07 (2), clause 2: the
        // conversation the call was made in, refused before anything runs
        // when malformed. The gate reads it only for a session with no
        // execution record.
        let call_conversation = match meta {
            Some(meta) => super::context_args::parse_conversation_id(meta)?,
            None => None,
        };
        // 2b4. AEGIS ADR-140 D12, D10: the conversation's profile, one id,
        // never beside chosen contexts; refused before anything runs.
        let call_profile = match meta {
            Some(meta) => super::context_args::parse_meta_profile(meta)?,
            None => None,
        };

        // 2c. AEGIS ADR-129 D19: a session attested under an operator
        // escalation runs a call only while that escalation is active,
        // checked here at dispatch beside the session's policy evaluation.
        // A call dispatched before the end runs to its own completion; one
        // arriving after it is refused `operator_escalation_expired`.
        let escalation = self.active_session_escalation(&session).await?;

        // 2c2. ADR-035: a run's session ends with the run. The run's record
        // decides, so the answer does not wait for the session's own record
        // to be ended.
        if run_ended {
            return Err(SealSessionError::SessionInactive(
                crate::domain::seal_session::SessionStatus::Revoked {
                    reason: crate::application::ended_run_sessions::RUN_ENDED.to_string(),
                },
            ));
        }

        // 2d. AEGIS ADR-164 W5, W6: a workload's session runs a call only
        // while its binding stands at the revision its token named, its
        // issuer is active and its profile exists, each re-read here.
        self.workload_session_stands(&session).await?;

        // 2d2. ADR-111; ADR-081, Update of 2026-12-13: a session acting in
        // a team its person switched to runs a call only while that person
        // is an active member of the team and the colony is not suspended,
        // each read here as the request path reads and remembers them. A
        // session in a team with no person's switch into it (a user of the
        // team's own realm, a service account, a workload) has the colony's
        // status read the same way. An operator's session is not read.
        self.team_stands(&session).await?;

        // 2d3. ADR-073 §6: nothing is called in a suspended tenant.
        self.tenant_stands(&session).await?;

        // 2e. AEGIS ADR-148, Update of 2026-12-16: a call attested by the
        // person's own session token is a Zaru chat turn, and in a chat an
        // agent or a workflow is built by generation. Its direct changes
        // are refused before anything runs; reads and generation stay
        // open, and an API key's or a run's call is not a chat turn.
        if matches!(
            session.attested_by,
            crate::domain::seal_session::AttestingCredential::Interactive
        ) && CHAT_TURN_REFUSED_TOOLS.contains(&tool_name.as_str())
        {
            return Err(SealSessionError::PolicyViolation(
                crate::domain::mcp::PolicyViolation::ToolExplicitlyDenied {
                    tool_name: tool_name.clone(),
                },
            )
            .answered(CallerAnswer::GenerateOnlyInChat(
                GENERATE_ONLY_IN_CHAT_SENTENCE.to_string(),
            )));
        }

        // 2f. AEGIS DEC-93 clause 7: a call on an API key's session is held to
        // the scopes stored for the key, whatever its context, its profile
        // or an operator escalation admits.
        if let Some(held) = session.key_scopes.as_deref() {
            if let Err(sentence) =
                crate::domain::api_scope::ApiScope::key_may_call(held, &tool_name)
            {
                return Err(SealSessionError::PolicyViolation(
                    crate::domain::mcp::PolicyViolation::ToolExplicitlyDenied { tool_name },
                )
                .answered(CallerAnswer::KeyScopeMissing(sentence)));
            }
        }

        // 2g. aa ITEM-417: a call a run makes is held to the scopes of the key
        // that started the run too, read from the run's record (1a). A run's
        // own session with no record to read was refused there. Every other
        // session was attested by its caller's own credential: a key's holds
        // its list (2f), and a person's session or connection, or a
        // workload's, has none to hold.
        let run_scopes = run.as_ref().and_then(|run| run.key_scopes.clone());
        let stores = self
            .held_to_its_scopes(run_scopes.as_deref(), &tool_name, run.as_ref())
            .await?;
        // What this call starts carries what both hold.
        let key_scopes =
            crate::domain::api_scope::narrower_scopes(session.key_scopes.clone(), run_scopes);
        let key_scopes = if stores {
            key_scopes
        } else {
            crate::domain::api_scope::without_marks(key_scopes)
        };

        // 3. Get security context and tenant_id from the session.
        let security_context = session.security_context;

        // 4. Tenant is already carried on the session — no DB lookup needed.
        let tenant_id = session.tenant_id.clone();

        // 4b. AEGIS ADR-140 D6, D12: a conversation's call on a profile acts
        // with the profile's active bindings, read as the session's person,
        // as a run on it does with those written at its start.
        let call_contexts = match call_profile {
            Some(profile) => Some(
                self.profile_contexts(&tenant_id, session.user_id.as_deref(), profile)
                    .await?,
            ),
            None => call_contexts,
        };

        // 4b2. Zaru ADR-0071 D1 (c), D2, D3: a call acting as its person
        // reaches a connection only as the credential that attested its
        // session allows; refused before anything runs otherwise. The
        // profile of the API key or MCP connection that attested it governs
        // every tool of the call, and the call's own `_meta.profile` or
        // `_meta.contexts` only narrows it (AEGIS ADR-140 Updates,
        // 2026-12-13, D-b revised item 1 (a)).
        // A workload's session is bounded by its binding's profile on every
        // call, whatever its execution (AEGIS ADR-164 W6).
        let key_profile = match (acts_as_person, session.attested_by) {
            (true, crate::domain::seal_session::AttestingCredential::ApiKey { profile }) => profile,
            (_, crate::domain::seal_session::AttestingCredential::Workload { profile, .. }) => {
                Some(profile)
            }
            _ => None,
        };
        let (call_profile, call_contexts) = match (acts_as_person, session.user_id.as_deref()) {
            (true, Some(user_id)) => {
                self.bound_by_attestation(
                    session.attested_by,
                    &tool_name,
                    &tenant_id,
                    user_id,
                    call_profile,
                    call_contexts,
                )
                .await?
            }
            _ => (call_profile, call_contexts),
        };

        // 4b3. AEGIS ADR-140 D6: a call on a profile reaches a server only
        // through a connection the profile names, whatever dispatches it. A
        // call that carries no choice at all names none.
        let call_contexts = if call_profile.is_some() || key_profile.is_some() {
            Some(call_contexts.unwrap_or_default().named_only())
        } else {
            call_contexts
        };

        // 4c. Zaru ADR-0069 D1, D3, D4: a call for a family its person has
        // not connected is refused before anything runs; an absent `mailbox`
        // or `account` resolves to the person's own, which the answer names.
        let mut args = args;
        let named = match (acts_as_person, session.user_id.as_deref()) {
            (true, Some(user_id)) => {
                self.admit_person_connection(
                    &tool_name,
                    &mut args,
                    &tenant_id,
                    user_id,
                    call_contexts.as_ref(),
                )
                .await?
            }
            _ => None,
        };

        // 4d. Validate required arguments against the tool's input contract (ADR-055).
        ToolInputContract::validate(&tool_name, &args)
            .map_err(SealSessionError::InvalidArguments)?;

        // 4e. A secret's write: its value is taken out of the arguments here,
        // before the audit, the events, the judge or the gate see them, and
        // held for its person's answer.
        let secret_hold = self
            .hold_secret_value(
                &tool_name,
                &mut args,
                &tenant_id,
                session.user_id.as_deref(),
            )
            .await?;

        // 4f. AEGIS ADR-164 W2: a workload identity change is checked here,
        // before anything records it, and carries the record as it stands
        // for its approval card.
        if let Err(e) = self
            .admit_identity_change(
                &tool_name,
                &mut args,
                &tenant_id,
                session.user_id.as_deref(),
            )
            .await
        {
            self.discard_secret_hold(&tenant_id, secret_hold).await;
            return Err(e);
        }

        // 4g. Who the call acts for: the run's workload (1a2), else the
        // session's own subject and workload.
        let (caller_sub, workload) = match run_workload {
            Some((sub, workload)) => (Some(sub), Some(workload)),
            None => (session.user_id.clone(), session.workload.clone()),
        };

        // 5. Build caller identity from the call's subject, if it has one.
        //    An operator recorded at attestation is rebuilt an operator
        //    (AEGIS security-audits/014 §5, B's caveat); every other caller
        //    is rebuilt a consumer, as before, its tier the person's (AEGIS
        //    ADR-081, Update of 2026-12-12).
        let seal_caller_identity: Option<crate::domain::iam::UserIdentity> =
            match caller_sub.as_ref() {
                Some(uid) => Some(
                    match recorded_caller(
                        uid,
                        session.caller_identity_kind.as_ref(),
                        workload.as_ref(),
                        &tenant_id,
                    ) {
                        Some(recorded) => recorded,
                        None => crate::domain::iam::UserIdentity {
                            sub: uid.clone(),
                            realm_slug: "zaru-consumer".to_string(),
                            email: None,
                            email_verified: false,
                            name: None,
                            identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
                                zaru_tier: self.person_tier(uid, &security_context).await?,
                                tenant_id: tenant_id.clone(),
                            },
                        },
                    },
                ),
                None => None,
            };

        // 6. Build the authoritative TenantScope for this dispatch from the
        //    SEAL session's tenant + the reconstructed identity kind.
        let scope_identity_kind = seal_caller_identity
            .as_ref()
            .map(|id| id.identity_kind.clone())
            .unwrap_or_else(|| crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::from_security_context_name(
                    &security_context.name,
                )
                .unwrap_or(crate::domain::iam::ZaruTier::Free),
                tenant_id: tenant_id.clone(),
            });
        // The envelope this call arrived in: its session's id and digest,
        // which a run it starts keeps (AEGIS ADR-167 D1; ADR-164 W6).
        let mut tenant_scope = TenantScope::new(tenant_id.clone(), scope_identity_kind)
            .with_recorded_kind(session.caller_identity_kind.clone())
            .with_workload(workload)
            .with_key_scopes(key_scopes)
            .with_seal_attestation(
                crate::domain::seal_session::SealStartAttestation::of_envelope(
                    envelope.security_token().expose(),
                    &envelope.replay_nonce(),
                ),
            )
            .with_own_sign_in_at_route(
                at_route
                    && acts_as_person
                    && matches!(
                        session.attested_by,
                        crate::domain::seal_session::AttestingCredential::Interactive
                    )
                    && session.sign_in_client.as_deref()
                        == Some(crate::domain::edge_enrollment::ZARU_WEB_CLIENT),
            );
        if let Some(escalation) = &escalation {
            tenant_scope = tenant_scope.with_operator_escalation(
                crate::domain::iam::tenant_scope::EscalationScope {
                    aegis_role: escalation.aegis_role.clone(),
                },
            );
            if let Err(e) = self
                .audit_escalated_call(escalation, &tool_name, &args, &tenant_scope)
                .await
            {
                self.discard_secret_hold(&tenant_id, secret_hold).await;
                return Err(e);
            }
        }

        // 6b. ADR-129 — Updates, Y3: what an escalated key kept in another
        // workspace is told beside a refusal the move can cause. A read that
        // reaches every tenant (D17) looked there too.
        let workspace_note = session
            .operator_escalation
            .as_ref()
            .and_then(|e| e.left_workspace.as_deref())
            .filter(|_| {
                !(Self::reads_every_tenant(&args, &tenant_scope)
                    && Self::escalated_read_reaches_every_tenant(&tool_name, &args))
            })
            .map(crate::domain::operator_escalation::workspace_note);

        // 7. Delegate to unified dispatch core (iteration_number=0, empty audit history for SEAL path).
        let result = apart(|| {
            self.dispatch_tool_core(
                &agent_id,
                execution_id,
                &tenant_scope,
                &security_context,
                tool_name,
                args,
                0,
                Vec::new(),
                seal_caller_identity.as_ref(),
                call_contexts.as_ref(),
                call_conversation.as_deref(),
                call_profile,
                key_profile,
            )
        })
        .await;
        self.settle_secret_hold(&tenant_id, secret_hold, &result)
            .await;
        let result = match &workspace_note {
            Some(note) => result.map_err(|e| e.noting_workspace(note))?,
            None => result?,
        };

        // 5. Map ToolInvocationResult to Value for SEAL return type.
        match result {
            ToolInvocationResult::Direct(mut value) => {
                if let Some(answer) = value.as_object_mut() {
                    if let Some(note) =
                        workspace_note.filter(|_| answer.get("error").is_some_and(Value::is_string))
                    {
                        answer.insert("escalation_note".to_string(), Value::String(note));
                    }
                    // Zaru ADR-0069 D4: the binding the call used, by its
                    // context name.
                    if let Some((field, name)) = named {
                        answer
                            .entry(field.to_string())
                            .or_insert(Value::String(name));
                    }
                    // D5: a call with no execution record is answered in Zaru
                    // Web, where its person reads the request.
                    if acts_as_person
                        && answer.get("status").and_then(Value::as_str) == Some("approval_pending")
                    {
                        answer.insert(
                            "message".to_string(),
                            Value::String(APPROVAL_WAITS_IN_ZARU_WEB.to_string()),
                        );
                    }
                }
                Ok(value)
            }
            ToolInvocationResult::DispatchRequired(action) => Ok(serde_json::json!({
                "status": "dispatch_required",
                "action": format!("{:?}", action)
            })),
        }
    }

    /// Bound a call of a session acting as its person by the credential that
    /// attested the session (Zaru ADR-0071 D1 (c), D2, D3), for a tool of a
    /// connection family the person has connected; a family not connected,
    /// or not served by the node, is left to [`Self::admit_person_connection`].
    ///
    /// - An API key (or MCP connection) on a profile is bounded by it for
    ///   every tool (AEGIS ADR-140 Updates, 2026-12-13, D-b revised item 1
    ///   (a)): a call naming no profile and choosing no binding takes the
    ///   key's profile and its bindings; a call's `_meta.profile` or
    ///   `_meta.contexts` keeps only the bindings the key's profile chose
    ///   too. Its tools are admitted by both at the profile check.
    /// - An API key reaches a connection only through those bindings; a
    ///   family none of them names is refused with D1 (e)'s key sentence
    ///   and `needs` naming the Profiles page.
    /// - The person's own chat turn (the person's session token, a call
    ///   carrying the turn's choice in `_meta.contexts`) that chose nothing
    ///   for the family is refused with the sentence for a family connected
    ///   but not chosen, and the family's `needs`. A turn on a profile that
    ///   names no usable connection of the family is refused
    ///   `CONNECTION_NOT_IN_PROFILE`, with `needs` naming that profile's page
    ///   (AEGIS ADR-140 D6). A call with no choice at all keeps its rule.
    ///
    /// Answers the call's profile and contexts, as they then stand.
    async fn bound_by_attestation(
        &self,
        attested_by: crate::domain::seal_session::AttestingCredential,
        tool_name: &str,
        tenant_id: &TenantId,
        user_id: &str,
        call_profile: Option<uuid::Uuid>,
        call_contexts: Option<crate::domain::execution::ExecutionContexts>,
    ) -> Result<
        (
            Option<uuid::Uuid>,
            Option<crate::domain::execution::ExecutionContexts>,
        ),
        SealSessionError,
    > {
        use crate::application::credential_service::{
            connection_key, connection_needs, not_chosen_sentence, not_in_profile_sentence,
            KEY_REACHES_NONE,
        };
        use crate::domain::execution::ServerChoice;
        use crate::domain::seal_session::{AttestingCredential, RefusalNeeds};
        let (call_profile, call_contexts) = match attested_by {
            AttestingCredential::ApiKey {
                profile: Some(key_profile),
            }
            | AttestingCredential::Workload {
                profile: key_profile,
                ..
            } => {
                let key_contexts = self
                    .profile_contexts(tenant_id, Some(user_id), key_profile)
                    .await?;
                let chose_binding = call_contexts.as_ref().is_some_and(|contexts| {
                    contexts
                        .servers()
                        .any(|(_, choice)| matches!(choice, ServerChoice::Bindings(_)))
                });
                match call_profile {
                    None if !chose_binding => (Some(key_profile), Some(key_contexts)),
                    _ => (
                        call_profile,
                        Some(call_contexts.unwrap_or_default().narrowed_by(&key_contexts)),
                    ),
                }
            }
            _ => (call_profile, call_contexts),
        };
        let Some(key) = connection_key(tool_name, &self.remote_tool_servers) else {
            return Ok((call_profile, call_contexts));
        };
        let connected = matches!(
            self.person_bindings(tenant_id, user_id, key).await?,
            Some(bindings) if !bindings.is_empty()
        );
        if !connected {
            return Ok((call_profile, call_contexts));
        }
        let not_given = |contexts: &Option<crate::domain::execution::ExecutionContexts>| {
            contexts
                .as_ref()
                .is_none_or(|contexts| contexts.server(key) == ServerChoice::NotGiven)
        };
        match attested_by {
            AttestingCredential::ApiKey { .. }
            | AttestingCredential::Issued
            | AttestingCredential::Workload { .. } => {
                if not_given(&call_contexts) {
                    return Err(super::gateway::binding_required_needing(
                        KEY_REACHES_NONE.to_string(),
                        RefusalNeeds::profile(None),
                    ));
                }
                Ok((call_profile, call_contexts))
            }
            AttestingCredential::Interactive => {
                if let Some(profile) = call_profile.filter(|_| not_given(&call_contexts)) {
                    let sentence = not_in_profile_sentence(self.server_display_name(key));
                    return Err(SealSessionError::NotFound(sentence.clone()).answered(
                        CallerAnswer::ConnectionNotInProfile(sentence)
                            .needing(RefusalNeeds::profile(Some(profile))),
                    ));
                }
                if call_profile.is_none() && call_contexts.is_some() && not_given(&call_contexts) {
                    return Err(super::gateway::binding_required_needing(
                        not_chosen_sentence(self.server_display_name(key)),
                        connection_needs(key),
                    ));
                }
                Ok((call_profile, call_contexts))
            }
        }
    }

    /// Admit a call of a session acting as its person against the person's
    /// connections (Zaru ADR-0069 D1, D3, D4). A tool of a connection family
    /// (`connection_key`) the person holds no active binding of is refused
    /// `CREDENTIAL_BINDING_REQUIRED` with D3's sentence. For a mail or
    /// calendar tool, an absent `mailbox` or `account` is written as the
    /// binding D4 resolves (the only one, else the newest, within the call's
    /// choice); a given one is named when it is one of the person's. Answers
    /// the answer's field and the binding's context name, when there is one
    /// to name. A family the node does not serve is left to its own path.
    async fn admit_person_connection(
        &self,
        tool_name: &str,
        args: &mut Value,
        tenant_id: &TenantId,
        user_id: &str,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
    ) -> Result<Option<(&'static str, String)>, SealSessionError> {
        use crate::application::credential_service::{
            connection_key, not_connected_sentence, CALENDAR_CHOICE_KEY,
        };
        use crate::domain::credential::CredentialProvider;
        let Some(key) = connection_key(tool_name, &self.remote_tool_servers) else {
            return Ok(None);
        };
        let Some(bindings) = self.person_bindings(tenant_id, user_id, key).await? else {
            return Ok(None);
        };
        if bindings.is_empty() {
            return Err(super::gateway::binding_required(
                not_connected_sentence(self.server_display_name(key)),
                Some(key),
            ));
        }
        let (argument, field, resolve): (_, _, fn(_, &_) -> _) = match key {
            CredentialProvider::IMAP => (
                "mailbox",
                "mailbox_name",
                crate::application::tools::builtin_mail::own_for_absent,
            ),
            CALENDAR_CHOICE_KEY => (
                "account",
                "account_name",
                crate::application::tools::builtin_calendar::own_for_absent,
            ),
            _ => return Ok(None),
        };
        if let Some(given) = args.get(argument).filter(|given| !given.is_null()) {
            let named = given.as_str().and_then(|raw| {
                bindings
                    .iter()
                    .find(|binding| binding.id.0.to_string() == raw || binding.name == raw)
            });
            return Ok(named.map(|binding| (field, binding.name.clone())));
        }
        let Some(arguments) = args.as_object_mut() else {
            return Ok(None);
        };
        let choice = call_contexts
            .map(|contexts| contexts.server(key))
            .unwrap_or(crate::domain::execution::ServerChoice::NotGiven);
        Ok(resolve(bindings, &choice).map(|binding| {
            arguments.insert(
                argument.to_string(),
                Value::String(binding.id.0.to_string()),
            );
            (field, binding.name)
        }))
    }

    /// The person's plan context, which an operator escalation adds to the
    /// operator's (Zaru ADR-0069 D7), for the plan `tier` the session was
    /// attested with. A call's evaluation, the context-tools listing and the
    /// discovery tools read it here, so what is listed is what may be called.
    pub(super) async fn escalated_plan(
        &self,
        tier: Option<&str>,
    ) -> Result<Option<crate::domain::security_context::SecurityContext>, SealSessionError> {
        self.security_context_repo
            .find_by_name(&Self::person_plan_context(tier))
            .await
            .map_err(SealSessionError::context_unread)
    }

    /// The active operator escalation `session` was attested under, if any
    /// (AEGIS ADR-129 D19). A session bound to an escalation that has ended,
    /// or on a node without the escalation service, is refused.
    ///
    /// Once the escalation is found active, the operator's federated record
    /// is re-read on every escalated call (ADR-129 — Updates, V1): a record
    /// that no longer grants the escalation's role ends every active
    /// escalation of that person (`operator_demoted`) and refuses the call
    /// `operator_escalation_expired`; a record that cannot be read, or a
    /// node that cannot read it, refuses the call and ends nothing (V5).
    pub(super) async fn active_session_escalation(
        &self,
        session: &crate::domain::seal_session::SealSession,
    ) -> Result<Option<crate::domain::operator_escalation::OperatorEscalation>, SealSessionError>
    {
        use crate::application::operator_escalation_service::OperatorEscalationError;
        let Some(binding) = &session.operator_escalation else {
            return Ok(None);
        };
        let service = self
            .operator_escalations
            .as_ref()
            .ok_or(SealSessionError::OperatorEscalationExpired)?;
        let checked = match service.check_active(binding.escalation_id).await {
            Ok(escalation) => service.confirm_role(&escalation).await.map(|()| escalation),
            Err(e) => Err(e),
        };
        match checked {
            Ok(escalation) => Ok(Some(escalation)),
            Err(OperatorEscalationError::Expired) => {
                Err(SealSessionError::OperatorEscalationExpired)
            }
            Err(e) => Err(SealSessionError::InternalError(format!(
                "operator escalation check failed: {e}"
            ))),
        }
    }

    /// Refuse a call of a workload's session whose binding no longer stands
    /// (AEGIS ADR-164 W5, W6): revised, withdrawn or deleted, its issuer
    /// withdrawn, or its profile deleted. The session is refused as revoked.
    /// A node that cannot read the registry refuses the call and ends
    /// nothing; a session no machine token attested is not read.
    async fn workload_session_stands(
        &self,
        session: &crate::domain::seal_session::SealSession,
    ) -> Result<(), SealSessionError> {
        use crate::application::workload_session::WorkloadStanding;
        let Some(workload) = &session.workload else {
            return Ok(());
        };
        let Some(sessions) = self.workload_sessions.as_ref() else {
            return Err(SealSessionError::InternalError(
                "workload identity is not configured on this node".to_string(),
            ));
        };
        match sessions.standing(&session.tenant_id, workload).await {
            WorkloadStanding::Stands => Ok(()),
            WorkloadStanding::Withdrawn => Err(SealSessionError::SessionInactive(
                crate::domain::seal_session::SessionStatus::Revoked {
                    reason: crate::application::workload_session::BINDING_WITHDRAWN.to_string(),
                },
            )),
            WorkloadStanding::Unavailable(e) => Err(SealSessionError::InternalError(format!(
                "the workload's binding could not be read: {e}"
            ))),
        }
    }

    /// Refuse a call of a session acting in a team its person switched to
    /// (ADR-111) when the person is not an active member of the team (403
    /// `NOT_A_TEAM_MEMBER`) or the colony is suspended (402
    /// `COLONY_SUSPENDED`). The session's record is unchanged: its next
    /// call reads the team again. A node that cannot read the team refuses
    /// the call.
    ///
    /// A session that acts in a team with no person's switch into it (a
    /// user of the team's own realm, a service account, a workload) has no
    /// membership to read: the colony's status alone is read, and answered
    /// the same way. An operator's session, one bound to an operator
    /// escalation, and a session outside a team are not read.
    async fn team_stands(
        &self,
        session: &crate::domain::seal_session::SealSession,
    ) -> Result<(), SealSessionError> {
        use crate::application::request_context_cache::TeamSessionRefusal;
        use crate::domain::seal_session::SessionStatus;
        let switched = session.acts_in_switched_team();
        if !switched && !session.acts_in_team_with_no_switch() {
            return Ok(());
        }
        let Some(access) = self.team_session_access.get() else {
            return Err(SealSessionError::InternalError(
                "team access is not configured on this node".to_string(),
            ));
        };
        let refused = |reason: &str, answer: CallerAnswer| {
            SealSessionError::SessionInactive(SessionStatus::Revoked {
                reason: reason.to_string(),
            })
            .answered(answer)
        };
        let refusal = if switched {
            // A session with no person is no one's membership: refused.
            let user_sub = session.user_id.as_deref().unwrap_or_default();
            access.session_refusal(user_sub, &session.tenant_id).await
        } else {
            access.status_refusal(&session.tenant_id).await
        };
        match refusal {
            None => Ok(()),
            Some(TeamSessionRefusal::Suspended) => {
                Err(refused("colony_suspended", CallerAnswer::ColonySuspended))
            }
            Some(TeamSessionRefusal::NotAMember) => {
                Err(refused("not_a_team_member", CallerAnswer::NotATeamMember))
            }
            Some(TeamSessionRefusal::Unavailable) => Err(SealSessionError::InternalError(
                "the session's team could not be read".to_string(),
            )),
        }
    }

    /// Refuse a call of a session whose tenant is suspended (ADR-073 §6; 403
    /// `TENANT_SUSPENDED`). The session's record is unchanged: it goes on once
    /// the tenant is active again. A registry that cannot be read refuses the
    /// call. An operator's session, and one bound to an operator escalation,
    /// are not read: operators are who opens a tenant again.
    pub(super) async fn tenant_stands(
        &self,
        session: &crate::domain::seal_session::SealSession,
    ) -> Result<(), SealSessionError> {
        use crate::application::tenant_standing::TenantRefusal;
        let operators = session.operator_escalation.is_some()
            || matches!(
                session.caller_identity_kind,
                Some(crate::domain::iam::IdentityKind::Operator { .. })
            );
        let Some(standings) = self.tenant_standings.get().filter(|_| !operators) else {
            return Ok(());
        };
        match standings.refusal(&session.tenant_id).await {
            None => Ok(()),
            Some(TenantRefusal::Suspended) => Err(SealSessionError::SessionInactive(
                crate::domain::seal_session::SessionStatus::Revoked {
                    reason: "tenant_suspended".to_string(),
                },
            )
            .answered(CallerAnswer::TenantSuspended)),
            Some(TenantRefusal::Unread) => Err(SealSessionError::InternalError(
                "the session's tenant could not be read".to_string(),
            )),
        }
    }

    /// Whether the person `sub` acts in `tenant_id` now
    /// ([`acts_in_workspace_now`](crate::application::active_member::acts_in_workspace_now)).
    pub(super) async fn person_acts_now(
        &self,
        tenant_id: &TenantId,
        sub: &str,
    ) -> Result<(), crate::application::active_member::NotActive> {
        crate::application::active_member::acts_in_workspace_now(
            self.team_repo.as_deref(),
            self.membership_repo.as_deref(),
            tenant_id,
            sub,
        )
        .await
    }

    /// Audit a call made under an operator escalation (AEGIS ADR-129 D18):
    /// the tool and the tenant it acts on, `*` when an escalated read can
    /// reach every tenant (D17). A call naming another tenant also emits
    /// `TenantEvent::AdminCrossTenantAccess` (ADR-056: non-optional). An
    /// audit row that cannot be written refuses the call.
    async fn audit_escalated_call(
        &self,
        escalation: &crate::domain::operator_escalation::OperatorEscalation,
        tool_name: &str,
        args: &Value,
        scope: &TenantScope,
    ) -> Result<(), SealSessionError> {
        let named = args
            .get("tenant_id")
            .and_then(|v| v.as_str())
            .or_else(|| args.get("tenant").and_then(|v| v.as_str()));
        let target = match named {
            Some(tenant) => tenant.to_string(),
            None if Self::escalated_read_reaches_every_tenant(tool_name, args) => "*".to_string(),
            None => scope.authenticated_tenant.as_str().to_string(),
        };
        if let Some(named) = named {
            if let Ok(target_tenant) = TenantId::from_string(named) {
                if target_tenant != scope.authenticated_tenant && scope.may_name_tenant_as_admin() {
                    self.event_bus.publish_tenant_event(
                        crate::domain::events::TenantEvent::AdminCrossTenantAccess {
                            admin_identity: escalation.system_sub.clone(),
                            target_tenant_id: target_tenant,
                            accessed_at: Utc::now(),
                        },
                    );
                }
            }
        }
        let service = self
            .operator_escalations
            .as_ref()
            .ok_or(SealSessionError::OperatorEscalationExpired)?;
        service
            .audit_tool_call(escalation, tool_name, &target)
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!("operator escalation audit failed: {e}"))
            })
    }

    /// The reads an active escalation widens to every tenant when no
    /// `tenant_id` is named (AEGIS ADR-129 D17): `aegis.task.list` without
    /// an `agent_id`, and `aegis.task.status`, `aegis.task.logs` and
    /// `aegis.workflow.logs` by execution id, and `aegis.workflow.status`
    /// for a run's steps (`view: "steps"`), not for its whole record.
    pub(super) fn escalated_read_reaches_every_tenant(tool_name: &str, args: &Value) -> bool {
        match tool_name {
            "aegis.task.list" => args.get("agent_id").is_none(),
            "aegis.task.status" | "aegis.task.logs" | "aegis.workflow.logs" => true,
            "aegis.workflow.status" => args.get("view").and_then(Value::as_str) == Some("steps"),
            _ => false,
        }
    }

    /// The scope `aegis.workflow.status` reads in: under an active escalation
    /// that names no tenant, a run's steps are read in the run's own (AEGIS
    /// ADR-129 D17). Everything else, and a run no tenant holds, is read in
    /// the caller's.
    pub(super) async fn status_scope(
        &self,
        args: &Value,
        scope: &TenantScope,
    ) -> Result<TenantScope, SealSessionError> {
        let mut read_in = scope.clone();
        if !Self::reads_every_tenant(args, scope)
            || !Self::escalated_read_reaches_every_tenant("aegis.workflow.status", args)
        {
            return Ok(read_in);
        }
        let run = args
            .get("execution_id")
            .and_then(Value::as_str)
            .and_then(|id| uuid::Uuid::parse_str(id).ok());
        if let (Some(run), Some(runs)) = (run, &self.workflow_execution_repo) {
            let own = runs
                .find_tenant_id_by_execution(crate::domain::execution::ExecutionId(run))
                .await
                .map_err(|e| {
                    SealSessionError::InternalError(format!("the run's tenant was not read: {e}"))
                })?;
            if let Some(own) = own {
                read_in.authenticated_tenant = own;
            }
        }
        Ok(read_in)
    }

    /// Internal orchestrator-driven tool invocation (Gateway pattern).
    /// Resolves the SecurityContext from the execution's `security_context_name`
    /// (ADR-083), then delegates to `dispatch_tool_core`.
    ///
    /// `tenant_id` is passed by the caller — for the inner loop path this comes from
    /// `ExecutionContext::tenant_id` (sourced from the execution record at loop init),
    /// avoiding a redundant per-call DB lookup just to recover the tenant.
    pub async fn invoke_tool_internal(
        &self,
        agent_id: &AgentId,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_id: TenantId,
        iteration_number: u8,
        tool_audit_history: Vec<TrajectoryStep>,
        tool_name: String,
        args: Value,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // Every call here is an agent's, and a Human gate is answered by its
        // person: refused before anything is read, so whatever the store
        // holds of the execution (AEGIS ADR-141 CLAUSE-1158).
        if tool_name == "aegis.workflow.signal" {
            return Ok(super::workflows::gate_left_open(
                super::workflows::A_PERSON_ANSWERS,
            ));
        }
        // A secret's write or delete is its person's own call, made through
        // their session: an agent's arguments are kept with its iterations,
        // and a value must never be.
        if super::secrets::changes_a_secret(&tool_name)
            || super::identity::identity_change(&tool_name).is_some()
        {
            return Err(SealSessionError::InvalidArguments(format!(
                "{tool_name} is a person's own call through their session; a run's agent cannot make it"
            )));
        }
        // 1. Load the execution to obtain its security_context_name (ADR-083).
        // Use the unscoped lookup — the caller holds a trusted orchestrator-provisioned
        // ExecutionId. tenant_id is already provided by the caller.
        let execution = self
            .execution_service
            .get_execution_unscoped(execution_id)
            .await
            .map_err(|e| {
                SealSessionError::MalformedPayload(format!(
                    "Failed to load execution {execution_id}: {e}"
                ))
                .answered(crate::domain::seal_session::CallerAnswer::Internal(
                    crate::domain::seal_session::InternalFailure::Server,
                ))
            })?;

        // 1b. aa ITEM-417: the run's call is held to the scopes of the key
        // that started the run.
        let stores = self
            .held_to_its_scopes(
                execution.key_scopes.as_deref(),
                &tool_name,
                Some(&execution),
            )
            .await?;
        let key_scopes = if stores {
            execution.key_scopes.clone()
        } else {
            crate::domain::api_scope::without_marks(execution.key_scopes.clone())
        };

        // Extract the caller identity from the parent execution's initiating_user_sub:
        // the person the execution acts for, or none. It is never a service
        // account's subject: a workflow-started agent state records the
        // workflow's starter, and a service account with no workflow records
        // none (AEGIS ADR-132's Update, G2; `execution::person_sub`). A row
        // written before that rule may still hold the worker's subject.
        // Its tier is set below, once the security context is loaded.
        // An operator recorded with the person at start is rebuilt an
        // operator (AEGIS security-audits/014 §5, B's caveat); every other
        // person is rebuilt a consumer, as before.
        let mut caller_identity: Option<crate::domain::iam::UserIdentity> =
            execution.initiating_user_sub.as_ref().map(|sub| {
                match recorded_caller(
                    sub,
                    execution.initiating_user_kind.as_ref(),
                    execution.workload_initiator.as_ref(),
                    &execution.tenant_id,
                ) {
                    Some(recorded) => recorded,
                    None => crate::domain::iam::UserIdentity {
                        sub: sub.clone(),
                        realm_slug: "zaru-consumer".to_string(),
                        email: None,
                        email_verified: false,
                        name: None,
                        identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
                            zaru_tier: crate::domain::iam::ZaruTier::Free,
                            tenant_id: execution.tenant_id.clone(),
                        },
                    },
                }
            });

        let security_context = self
            .security_context_repo
            .find_by_name(&execution.security_context_name)
            .await
            .map_err(|e| {
                if e.is::<crate::domain::node_config::ClosedContext>() {
                    return SealSessionError::context_unread(e);
                }
                SealSessionError::MalformedPayload(format!(
                    "Failed to load security context '{}': {e}",
                    execution.security_context_name
                ))
                .answered(crate::domain::seal_session::CallerAnswer::Internal(
                    crate::domain::seal_session::InternalFailure::Server,
                ))
            })?
            .ok_or_else(|| {
                SealSessionError::MalformedPayload(format!(
                    "Security context '{}' not found for execution {execution_id}",
                    execution.security_context_name
                ))
                .answered(crate::domain::seal_session::CallerAnswer::Internal(
                    crate::domain::seal_session::InternalFailure::Server,
                ))
            })?;

        // The person's tier (AEGIS ADR-081, Update of 2026-12-12); an
        // operator has none.
        if let Some(identity) = caller_identity
            .as_mut()
            .filter(|identity| takes_person_tier(&identity.identity_kind))
        {
            let tier = self
                .person_tier(&identity.sub, &security_context)
                .await
                .map_err(|e| {
                    e.answered(crate::domain::seal_session::CallerAnswer::Internal(
                        crate::domain::seal_session::InternalFailure::Server,
                    ))
                })?;
            if let crate::domain::iam::IdentityKind::ConsumerUser { zaru_tier, .. } =
                &mut identity.identity_kind
            {
                *zaru_tier = tier;
            }
        }

        // Build the authoritative TenantScope for this internal dispatch from
        // the parent execution's tenant + the reconstructed caller identity.
        let scope_identity_kind = caller_identity
            .as_ref()
            .map(|id| id.identity_kind.clone())
            .unwrap_or_else(|| crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Free,
                tenant_id: tenant_id.clone(),
            });
        let tenant_scope = TenantScope::new(tenant_id.clone(), scope_identity_kind)
            .with_recorded_kind(execution.initiating_user_kind.clone())
            .with_workload(execution.workload_initiator.clone())
            .with_key_scopes(key_scopes);

        // 2. Delegate to unified dispatch core.
        apart(|| {
            self.dispatch_tool_core(
                agent_id,
                execution_id,
                &tenant_scope,
                &security_context,
                tool_name,
                args,
                iteration_number,
                tool_audit_history,
                caller_identity.as_ref(),
                None,
                None,
                None,
                None,
            )
        })
        .await
    }

    /// Unified tool dispatch core shared by both SEAL (`invoke_tool`) and
    /// container (`invoke_tool_internal`) paths. Contains ALL dispatch logic:
    /// - ADR-073 operator-only param stripping
    /// - SecurityContext policy enforcement
    /// - Inner-loop semantic judge (ADR-049)
    /// - aegis.* built-in tool dispatch
    /// - try_invoke_builtin fallback (cmd.run, fs.*, web.*, aegis.schema.*)
    /// - SEAL gateway fallback
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_tool_core(
        &self,
        agent_id: &AgentId,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_scope: &TenantScope,
        security_context: &crate::domain::security_context::SecurityContext,
        tool_name: String,
        args: Value,
        iteration_number: u8,
        tool_audit_history: Vec<TrajectoryStep>,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        // A conversation's choices from the call's payload (AEGIS ADR-132
        // S7); `None` on every path but the invoke route's.
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
        // The conversation the call names in its payload's
        // `_meta.conversation_id` (AEGIS ADR-126, Update of 2026-10-07 (2),
        // clause 2); `None` on every path but the invoke route's.
        call_conversation: Option<&str>,
        // The profile the call names in its payload's `_meta.profile` (AEGIS
        // ADR-140 D12); `None` on every path but the invoke route's.
        call_profile: Option<uuid::Uuid>,
        // The profile of the API key or MCP connection that attested the
        // call's session, which governs every tool beside the call's own
        // (AEGIS ADR-140 Updates, 2026-12-13, D-b revised item 1 (a));
        // `None` on every path but the invoke route's.
        key_profile: Option<uuid::Uuid>,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // Convenience binding for code paths that only need the authenticated
        // tenant — agent lookups, judge spawning, gateway forwarding, etc.
        // All `aegis.*` arg-bearing tool dispatch goes through `enforce_tenant_arg`.
        let tenant_id = &tenant_scope.authenticated_tenant;
        // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1: a tool of a
        // former server name is the server's own tool from here on.
        let tool_name = match self.remote_tool_former_names.tool(&tool_name) {
            std::borrow::Cow::Owned(resolved) => resolved,
            std::borrow::Cow::Borrowed(_) => tool_name,
        };
        let invocation_id = ToolInvocationId::new();
        let started_at = Instant::now();
        self.publish_invocation_requested(
            invocation_id,
            execution_id,
            *agent_id,
            &tool_name,
            &args,
        );

        // ADR-073: Strip operator-only parameters for consumer tier contexts
        // (zaru-*) and tenant user contexts (aegis-tenant-*, AEGIS
        // security-audits/014): neither may pass `force` or `version`
        // through to tool handlers — those are operator-level overrides.
        let mut args = args;
        if crate::domain::security_context::strips_operator_only_params(&security_context.name) {
            if let Some(map) = args.as_object_mut() {
                for key in &["force", "version"] {
                    if map.remove(*key).is_some() {
                        tracing::info!(
                            param = *key,
                            "Stripped operator-only parameter from consumer tier tool call"
                        );
                    }
                }
            }
        }

        // Normalize relative paths for fs.* tools to /workspace before policy check.
        // The agent container's working directory is /workspace, so a relative path
        // like "solution.py" is equivalent to "/workspace/solution.py".
        if tool_name.starts_with("fs.") {
            if let Some(path_val) = args.get("path").and_then(|v| v.as_str()) {
                if !path_val.starts_with('/') {
                    let normalized = format!("/workspace/{}", path_val);
                    args["path"] = serde_json::Value::String(normalized);
                }
            }
        }

        // A person's own server is admitted by `own_servers` (AEGIS ADR-137
        // R9). A context that does not admit the server is unchanged, so the
        // call is refused here.
        let own_family = self.own_server_family(&tool_name);
        let security_context = self.admitting_own_server(security_context, &tool_name);
        // Enforce SecurityContext constraints (e.g. subcommand_allowlist for cmd.run)
        if let Err(violation) = security_context.evaluate(&tool_name, &args) {
            let (violation_type, details) = Self::map_policy_violation(&violation);
            self.event_bus
                .publish_mcp_event(MCPToolEvent::PolicyViolation {
                    execution_id,
                    agent_id: *agent_id,
                    tool_name: tool_name.clone(),
                    violation_type,
                    details: details.clone(),
                    blocked_at: Utc::now(),
                });
            // Record the blocked tool name on the iteration so validators can
            // surface policy violations to the judge agent (ADR-049).
            if let Err(e) = self
                .execution_service
                .store_policy_violation(execution_id, tool_name.clone())
                .await
            {
                tracing::warn!(
                    execution_id = %execution_id,
                    error = %e,
                    "Failed to record policy violation on iteration"
                );
            }
            self.publish_invocation_failed(
                invocation_id,
                execution_id,
                *agent_id,
                format!("Policy violation: {details}"),
            );
            return Err(SealSessionError::PolicyViolation(violation));
        }

        // --- The per-tool operator gate (AEGIS security-audits/014 §5, B) ---
        // After the context admitted the call and before the profile, the
        // judge, the approval gate and the tool: a tool only an operator may
        // call is refused to every caller who is not one, whatever context
        // the call carries. Nothing runs and nothing is held for it.
        if !crate::infrastructure::tool_router::ToolRouter::operator_gate_admits(
            tenant_scope,
            &security_context.name,
            &tool_name,
        ) {
            let sentence = operator_only_sentence(&tool_name);
            self.event_bus
                .publish_mcp_event(MCPToolEvent::PolicyViolation {
                    execution_id,
                    agent_id: *agent_id,
                    tool_name: tool_name.clone(),
                    violation_type: crate::domain::events::ViolationType::ToolNotAllowed,
                    details: sentence.clone(),
                    blocked_at: Utc::now(),
                });
            if let Err(e) = self
                .execution_service
                .store_policy_violation(execution_id, tool_name.clone())
                .await
            {
                tracing::warn!(
                    execution_id = %execution_id,
                    error = %e,
                    "Failed to record policy violation on iteration"
                );
            }
            self.publish_invocation_failed(
                invocation_id,
                execution_id,
                *agent_id,
                format!("Policy violation: {sentence}"),
            );
            return Err(SealSessionError::PolicyViolation(
                crate::domain::mcp::PolicyViolation::ToolExplicitlyDenied {
                    tool_name: tool_name.clone(),
                },
            )
            .answered(CallerAnswer::OperatorOnly(sentence)));
        }

        // --- The run's network (AEGIS ADR-169, Update of 2026-12-23) ---
        // An agent of a narrowed run is refused what would go past the run's
        // network, before the profile, the judge, the approval gate and the
        // tool. The inner loop is shown the same sentence. So is an agent of
        // a run whose files have not landed (`unlanded_runs.rs`).
        let narrowed = self
            .narrowed_run_refusal(tenant_id, execution_id, &tool_name)
            .await;
        let by_its_network = narrowed.is_some();
        let refused = match narrowed {
            Some(sentence) => Some(sentence),
            None => {
                self.run_origin_refusal(tenant_scope, execution_id, &tool_name, &args)
                    .await
            }
        };
        if let Some(sentence) = refused {
            self.event_bus
                .publish_mcp_event(MCPToolEvent::PolicyViolation {
                    execution_id,
                    agent_id: *agent_id,
                    tool_name: tool_name.clone(),
                    violation_type: crate::domain::events::ViolationType::ToolNotAllowed,
                    details: sentence.clone(),
                    blocked_at: Utc::now(),
                });
            if let Err(e) = self
                .execution_service
                .store_policy_violation(execution_id, tool_name.clone())
                .await
            {
                tracing::warn!(
                    execution_id = %execution_id,
                    error = %e,
                    "Failed to record policy violation on iteration"
                );
            }
            self.publish_invocation_failed(
                invocation_id,
                execution_id,
                *agent_id,
                format!("Policy violation: {sentence}"),
            );
            let refusal = SealSessionError::InvalidArguments(sentence.clone());
            return Err(if by_its_network {
                refusal.answered(CallerAnswer::RunNetworkNarrowed(sentence))
            } else {
                refusal
            });
        }

        // --- An edge host is added by a person ---
        // Before the gate, so nobody is asked about a call that would be
        // refused after their yes.
        if let Err(sentence) = super::edge_spokes::adds_a_host_as_a_person(&tool_name, tenant_scope)
        {
            self.publish_invocation_failed(
                invocation_id,
                execution_id,
                *agent_id,
                sentence.to_string(),
            );
            return Ok(ToolInvocationResult::Direct(
                serde_json::json!({ "tool": tool_name, "error": sentence }),
            ));
        }

        // --- The host the call names (AEGIS ADR-117 §D; aegis-architecture
        // ITEM-513) ---
        // A call sent to a host runs its tool there as
        // `aegis.edge.fleet.invoke` does, so the profile and the gate below
        // treat it as one.
        let on_host = match self
            .pin_host(
                &tool_name,
                &mut args,
                &tenant_scope.authenticated_tenant,
                execution_id,
            )
            .await
        {
            Ok(on_host) => on_host,
            Err(e) => {
                self.publish_invocation_failed(
                    invocation_id,
                    execution_id,
                    *agent_id,
                    e.to_string(),
                );
                return Err(e);
            }
        };
        let sent_to_host = on_host.is_some();

        // --- The run's profile (AEGIS ADR-140 D7) ---
        // After the security context allowed the call and before the mail
        // tools' mailbox admission and the gate: a governed tool the
        // profile does not admit is refused, read from the profile as it
        // stands now, and nothing is written for it.
        // A key's or connection's profile is checked beside the call's: a
        // tool is admitted only when both admit it, so the call's
        // `_meta.profile` only narrows the key's (AEGIS ADR-140 Updates,
        // 2026-12-13, D-b revised item 1 (a)).
        let (run_chain, run_person, in_run) = self
            .chain_of_call(execution_id, call_profile, caller_identity)
            .await?;
        let caller_person = crate::application::execution::person_sub(caller_identity);
        // A workload's binding's profile is read as its owner reads it, as
        // the owner's key would be (AEGIS ADR-164 W6): the workload is no
        // person of its own.
        let key_person = match (key_profile, &tenant_scope.workload) {
            (Some(key), Some(_)) => match self.run_profiles.as_ref() {
                Some(profiles) => profiles.owner_of(tenant_id, key).await,
                None => None,
            },
            _ => caller_person.clone(),
        };
        let checks: Vec<(uuid::Uuid, Option<String>, bool)> = run_chain
            .all()
            .into_iter()
            .map(|profile| (profile, run_person.clone(), in_run))
            .chain(
                key_profile
                    .filter(|key| !run_chain.all().contains(key))
                    .map(|key| (key, key_person, false)),
            )
            .collect();
        // An active operator escalation adds the operator-only tools beside
        // a key's profile and the call's own; a run's profile keeps
        // governing them, and a profile that cannot be read refuses them
        // (AEGIS ADR-140, Update of 2026-12-24).
        let added_by_escalation = tenant_scope.is_escalated()
            && crate::domain::aegis_presets::added_by_escalation(&tool_name);
        for (profile, person, in_run) in &checks {
            let mut admitted = self
                .admit_by_profile(
                    tenant_id,
                    person.as_deref(),
                    *profile,
                    &tool_name,
                    execution_id,
                    call_contexts,
                )
                .await;
            if admitted.is_ok() && sent_to_host {
                admitted = self
                    .admit_by_profile(
                        tenant_id,
                        person.as_deref(),
                        *profile,
                        super::host_calls::FLEET_INVOKE,
                        execution_id,
                        call_contexts,
                    )
                    .await;
            }
            if let Err(refused) = admitted {
                if added_by_escalation
                    && !*in_run
                    && matches!(refused, ProfileRefusal::NotAdmitted(_))
                {
                    continue;
                }
                let refusal = refused.sentence(*in_run);
                self.event_bus
                    .publish_mcp_event(MCPToolEvent::PolicyViolation {
                        execution_id,
                        agent_id: *agent_id,
                        tool_name: tool_name.clone(),
                        violation_type: crate::domain::events::ViolationType::ToolNotAllowed,
                        details: refusal.clone(),
                        blocked_at: Utc::now(),
                    });
                if let Err(e) = self
                    .execution_service
                    .store_policy_violation(execution_id, tool_name.clone())
                    .await
                {
                    tracing::warn!(
                        execution_id = %execution_id,
                        error = %e,
                        "Failed to record policy violation on iteration"
                    );
                }
                self.publish_invocation_failed(
                    invocation_id,
                    execution_id,
                    *agent_id,
                    format!("Policy violation: {refusal}"),
                );
                return Err(refused.into_error(*profile, *in_run));
            }
        }
        // Every profile governing the call: the run's (or the call's
        // `_meta.profile`), bounded by its key's or connection's. A run or
        // schedule the call starts or stores carries them all, so it is
        // never wider than the call (AEGIS ADR-140 Updates, 2026-12-13, D-b
        // revised item 4 (d)).
        let run_chain = run_chain.narrowed_by(key_profile);
        // A starting call naming its own connections names only some of
        // its profiles' (D10, relaxed): one outside them is refused with
        // the profile named, before anything is held or asked.
        if STARTING_TOOLS.contains(&tool_name.as_str()) {
            let named = args
                .get(crate::domain::execution::PROFILE_INPUT_KEY)
                .and_then(|value| crate::domain::execution::read_profile_value(value).ok());
            // The definition the call starts is part of the chain too, so
            // a connection its own profile does not hold is refused here,
            // naming it, before anything starts or asks its person.
            let definition = self
                .definition_profile_of(&tool_name, &args, tenant_id)
                .await;
            let chain = run_chain.clone().chosen(named).narrowed_by(definition);
            let person = if in_run {
                run_person.clone()
            } else {
                caller_person.clone()
            };
            let outside = crate::application::profile_chain::contexts_outside_chain(
                self.run_profiles.as_deref(),
                tenant_id,
                person.as_deref(),
                &chain,
                args.get(crate::domain::execution::CONTEXTS_INPUT_KEY),
            )
            .await;
            let refusal = match outside {
                Ok(None) => None,
                Ok(Some(sentence)) => Some(SealSessionError::InvalidArguments(sentence)),
                Err(crate::application::profile_chain::ChainRefusal::Refused(sentence)) => {
                    Some(SealSessionError::InvalidArguments(sentence))
                }
                Err(crate::application::profile_chain::ChainRefusal::Failed(reason)) => {
                    Some(SealSessionError::InternalError(reason))
                }
            };
            if let Some(refusal) = refusal {
                self.publish_invocation_error(invocation_id, execution_id, *agent_id, &refusal);
                return Err(refusal);
            }
        }
        // What a run starts or schedules names only connections that run
        // chose, as its children do (Zaru ADR-0071 D3), before anything is
        // held or asked.
        if in_run {
            if let Err(refusal) = self
                .within_the_runs_choice(execution_id, &run_chain, &tool_name, &args)
                .await
            {
                self.publish_invocation_failed(
                    invocation_id,
                    execution_id,
                    *agent_id,
                    refusal.to_string(),
                );
                return Err(refusal);
            }
        }
        // An agent or workflow saved with a profile names one of its
        // saver's own (AEGIS ADR-140 Updates, 2026-12-13, D-b revised item
        // 4 (d)); a definition a tool saves is the tenant's, never
        // platform-wide.
        if DEFINITION_SAVING_TOOLS.contains(&tool_name.as_str()) {
            let person = if in_run {
                run_person.clone()
            } else {
                caller_person.clone()
            };
            if let Err(sentence) = crate::application::profile_chain::check_definition_profile(
                self.run_profiles.as_deref(),
                tenant_id,
                person.as_deref(),
                manifest_profile(&args),
                false,
            )
            .await
            {
                self.publish_invocation_failed(
                    invocation_id,
                    execution_id,
                    *agent_id,
                    sentence.clone(),
                );
                return Err(SealSessionError::InvalidArguments(sentence));
            }
        }

        // --- What a gated push or merge sends, read before the gate (AEGIS
        // ADR-151) ---
        // The call names only a repository or a number, so its card shows
        // the commits or the pull request as read here, never the model's
        // words for them; one that cannot be read is put to nobody.
        if self.tool_router.requires_approval(&tool_name) {
            let shown = match tool_name.as_str() {
                super::storage::PUSH_TOOL => {
                    self.show_commits_to_push(
                        &mut args,
                        caller_identity,
                        tenant_scope,
                        execution_id,
                    )
                    .await
                }
                super::pull_requests::MERGE_TOOL => {
                    let acting = self
                        .gateway_acting(
                            *agent_id,
                            execution_id,
                            tenant_id,
                            caller_identity,
                            call_contexts,
                        )
                        .await;
                    self.show_pull_request(
                        execution_id,
                        tenant_id,
                        &acting,
                        &security_context.name,
                        &mut args,
                    )
                    .await
                }
                _ => Ok(()),
            };
            if let Err(e) = shown {
                self.publish_invocation_failed(
                    invocation_id,
                    execution_id,
                    *agent_id,
                    e.to_string(),
                );
                return Err(e);
            }
        }

        // --- A gated mail tool's mailbox, admitted before the gate (AEGIS
        // ADR-125's Update of 2026-10-07 (3) clause 11) ---
        // A person is never asked about a call its mailbox or its arguments
        // would refuse, and the stored call and any standing choice name the
        // binding by id, never by a context name: an approved call is run
        // again with no call choices to resolve a name in.
        if crate::application::tools::builtin_mail::is_mail_tool(&tool_name)
            && self.tool_router.requires_approval(&tool_name)
        {
            if let Some(tools) = self.mail_tools.as_deref() {
                let acting = self
                    .mail_acting(
                        *agent_id,
                        execution_id,
                        tenant_id,
                        caller_identity,
                        call_contexts,
                    )
                    .await;
                match tools.admit_mailbox(&tool_name, &args, &acting).await {
                    Ok(admitted) => {
                        args["mailbox"] = Value::String(admitted.binding.0.to_string());
                        for (name, value) in admitted.shown {
                            args[name] = value;
                        }
                    }
                    Err(e) => {
                        self.publish_invocation_error(invocation_id, execution_id, *agent_id, &e);
                        return Err(e);
                    }
                }
            }
        }

        // --- A gated calendar tool's account and event, admitted before the
        // gate (AEGIS ADR-138 K7a, the mail tools' clause 11) ---
        // A person is never asked about a call its account, its arguments or
        // its event would refuse; the stored call names the account by id,
        // and the values a person reads (the event's title, times,
        // attendees, organiser) are the event's as read, never the model's.
        if crate::application::tools::builtin_calendar::is_calendar_tool(&tool_name)
            && self.tool_router.requires_approval(&tool_name)
        {
            if let Some(tools) = self.calendar_tools.as_deref() {
                let acting = self
                    .calendar_acting(
                        *agent_id,
                        execution_id,
                        tenant_id,
                        caller_identity,
                        call_contexts,
                    )
                    .await;
                match tools.admit(&tool_name, &args, &acting).await {
                    Ok(admitted) => {
                        args["account"] = Value::String(admitted.binding.0.to_string());
                        for (name, value) in admitted.shown {
                            args[name] = value;
                        }
                    }
                    Err(e) => {
                        self.publish_invocation_error(invocation_id, execution_id, *agent_id, &e);
                        return Err(e);
                    }
                }
            }
        }

        // --- The saved state a gated apply names, read before the gate
        // (AEGIS ADR-151) ---
        // The stored call carries the version and the manifest as they
        // stand, never the model's, so its person reads what a yes applies.
        if super::host_states::SAVED_STATE_APPLIES.contains(&tool_name.as_str())
            && self.tool_router.requires_approval(&tool_name)
        {
            // The tenant the apply acts in, resolved as its handler does.
            let tenant = Self::enforce_tenant_arg(&mut args.clone(), tenant_scope)?;
            // In a team a saved state's apply is its owner's or an admin's
            // (ADR-111 clause 8, DEC-159 c3), so nobody else is asked about
            // one. A machine's waits for one of them.
            if tenant_scope.workload.is_none() {
                let person = caller_identity.map(|id| id.sub.as_str());
                let refused = if tool_name == super::provider_states::PROVIDER_STATE_APPLY {
                    self.refuse_team_state_change(&tenant, person).await
                } else {
                    self.refuse_team_host_state_change(&tenant, person).await
                };
                if let Some(sentence) = refused {
                    self.publish_invocation_failed(
                        invocation_id,
                        execution_id,
                        *agent_id,
                        sentence.to_string(),
                    );
                    return Ok(ToolInvocationResult::Direct(
                        serde_json::json!({ "tool": tool_name, "error": sentence }),
                    ));
                }
            }
            let mut shown = self
                .show_state_to_apply(&tool_name, &tenant, &mut args)
                .await;
            // Of a provider state its person also reads what it is applied
            // through, and of a stored API's objects the plan.
            if shown.is_ok() && tool_name == super::provider_states::PROVIDER_STATE_APPLY {
                let acting = self
                    .gateway_acting(
                        *agent_id,
                        execution_id,
                        &tenant,
                        caller_identity,
                        call_contexts,
                    )
                    .await;
                shown = self
                    .show_plan_to_apply(&tenant, execution_id.0, &acting, &mut args)
                    .await;
            }
            if let Err(sentence) = shown {
                self.publish_invocation_failed(
                    invocation_id,
                    execution_id,
                    *agent_id,
                    sentence.clone(),
                );
                return Err(SealSessionError::InvalidArguments(sentence));
            }
        }

        // --- What a spoke's registration does with its key, read before the
        // gate (ADR-157 D10) ---
        if tool_name == crate::domain::tool_approval::SPOKE_REGISTER_TOOL
            && self.tool_router.requires_approval(&tool_name)
        {
            let tenant = Self::enforce_tenant_arg(&mut args.clone(), tenant_scope)?;
            if let Err(sentence) = self.show_what_registration_does(&tenant, &mut args).await {
                self.publish_invocation_failed(
                    invocation_id,
                    execution_id,
                    *agent_id,
                    sentence.clone(),
                );
                return Err(SealSessionError::InvalidArguments(sentence));
            }
        }

        // --- The hosts of a fleet call, asked before the gate whether they
        // hold the context it runs under ---
        if tool_name == super::fleet_contexts::FLEET_INVOKE
            && self.tool_router.requires_approval(&tool_name)
        {
            let shown = self
                .show_hosts_that_may_refuse(
                    tenant_id,
                    "tool_name",
                    &security_context.name,
                    &mut args,
                )
                .await;
            if let Err(sentence) = shown {
                self.publish_invocation_failed(
                    invocation_id,
                    execution_id,
                    *agent_id,
                    sentence.clone(),
                );
                return Err(SealSessionError::InvalidArguments(sentence));
            }
        }

        // --- The hosts of a fleet call and of a daemon release, read before
        // the gate (AEGIS ADR-117) ---
        // Its person reads which hosts they are, and the approved call keeps
        // to them.
        let tool_key = match tool_name.as_str() {
            super::fleet_contexts::FLEET_INVOKE => Some(Some("tool_name")),
            super::edge_spokes::DAEMON_RELEASE_TOOL => Some(None),
            _ => None,
        };
        if let Some(tool_key) = tool_key.filter(|_| self.tool_router.requires_approval(&tool_name))
        {
            let shown = self
                .show_hosts_of_call(tenant_id, tool_key, &mut args)
                .await;
            if let Err(sentence) = shown {
                self.publish_invocation_failed(
                    invocation_id,
                    execution_id,
                    *agent_id,
                    sentence.clone(),
                );
                return Err(SealSessionError::InvalidArguments(sentence));
            }
        }

        // The person who is asked reads whether the call's run is a lane's.
        self.show_lane_on_card(tenant_scope, execution_id, &tool_name, &mut args)
            .await;

        // --- Approval gate (ADR-126 D2) ---
        // After the security context allowed the call and before the
        // inner-loop judge: a call the policy forbids never reaches a person,
        // and a person is never asked about a call that is then rejected for
        // a reason they could not see.
        // An own server's call is resolved before the gate and before any
        // dial (AEGIS ADR-137 R8, R10). No binding: the refusal, and nothing
        // leaves the orchestrator. A context that does not admit own servers
        // never reaches this branch.
        let own_handover = if own_family.is_some()
            && self.admits_own_servers(&security_context.name)
        {
            let user_id = caller_identity.map(|id| id.sub.as_str());
            match (user_id, self.tool_credentials.as_ref()) {
                (Some(user_id), Some(source)) => {
                    let family = own_family.unwrap_or("");
                    let acting = self
                        .gateway_acting(
                            *agent_id,
                            execution_id,
                            tenant_id,
                            caller_identity,
                            call_contexts,
                        )
                        .await;
                    let chosen = self
                        .chosen_own_server(
                            tenant_id,
                            user_id,
                            family,
                            &acting.contexts,
                            !run_chain.is_empty() || key_profile.is_some(),
                            &mut args,
                        )
                        .await?;
                    match source
                        .own_mcp_handover(tenant_id, user_id, family, chosen)
                        .await
                    {
                        Ok(None) => {
                            return Err(super::gateway::binding_required(
                                crate::domain::own_mcp::binding_required_sentence(
                                    own_family.unwrap_or(""),
                                ),
                                None,
                            ));
                        }
                        Ok(some) => some,
                        Err(e) => {
                            return Err(super::gateway::own_server_unresolved(&tool_name, &e));
                        }
                    }
                }
                _ => {
                    return Err(super::gateway::binding_required(
                        crate::domain::own_mcp::binding_required_sentence(own_family.unwrap_or("")),
                        None,
                    ));
                }
            }
        } else {
            None
        };
        if let Some(handover) = &own_handover {
            if let Some(map) = args.as_object_mut() {
                map.insert(
                    "_own_mcp_binding".to_string(),
                    Value::String(handover.binding_id.0.to_string()),
                );
            }
        }
        let mut own_contract = self.tool_router.approval_contract(&tool_name);
        if own_handover.is_some() {
            own_contract.binding_argument = Some("_own_mcp_binding".to_string());
            own_contract.approval_summary = None;
        }
        // A call sent to a host also ends at a standing refusal of the tool
        // itself, given for no host, and of the fleet tool.
        let mut refused_with = Vec::new();
        if let Some(contract) = on_host {
            refused_with.push((tool_name.clone(), own_contract.binding_of(&args)));
            refused_with.push((super::host_calls::FLEET_INVOKE.to_string(), None));
            own_contract = contract;
        }
        let asks_its_person = sent_to_host
            || own_handover.is_some()
            || self.tool_router.requires_approval(&tool_name);

        let mut auto_allowed = None;
        // A gated call with no approval store has no one to ask: it is
        // refused, never run (security-audits/017).
        if self.tool_approval_service.is_none() && asks_its_person {
            let sentence = crate::application::tool_approval_service::no_approval_store(&tool_name);
            self.publish_invocation_failed(
                invocation_id,
                execution_id,
                *agent_id,
                sentence.clone(),
            );
            return Err(SealSessionError::ConfigurationError(sentence));
        }
        if let Some(approvals) = &self.tool_approval_service {
            if asks_its_person {
                use crate::application::tool_approval_service::{
                    GateOutcome, GatedCall, ToolApprovalError,
                };
                // ADR-126, Update of 2026-10-07 (2), clauses 2, 3, 3a and 3d:
                // a conversation's call names its own; a call of an execution
                // with a record takes the record's.
                let gated_conversation = self
                    .conversation_of_call(execution_id, call_conversation)
                    .await
                    .gated;
                let conversation_id = gated_conversation.as_deref();
                // ADR-126, Update of 2026-10-14, clause 1: a conversation's
                // call keeps its choice of bindings for the approved re-run;
                // a call of an execution with a record (its record governs)
                // and a call on a profile (the profile stands for it, AEGIS
                // ADR-140 D10) keep none.
                let contexts = match (call_contexts, run_chain.primary()) {
                    (Some(contexts), None) => match self.execution_record(execution_id).await? {
                        Some(_) => None,
                        None => Some(crate::application::tool_approval_service::stored_contexts(
                            contexts,
                        )),
                    },
                    _ => None,
                };
                let mut run_approval = self
                    .run_approval_of_call(
                        tenant_id,
                        execution_id,
                        &tool_name,
                        &args,
                        tenant_scope.workload.is_some(),
                        sent_to_host,
                    )
                    .await;
                // An App's connection is the agent's own choice here, and no
                // registered version consented to it.
                if tool_name == "aegis.provider_state.apply"
                    && own_contract.binding_of(&args).is_some()
                {
                    if let Some(run) = &mut run_approval {
                        run.approval = crate::domain::workflow::StepApproval::Ask;
                    }
                }
                let call = GatedCall {
                    key_scopes: tenant_scope.key_scopes.as_deref(),
                    workload: tenant_scope.workload.as_ref(),
                    tenant_id,
                    user_sub: caller_identity.map(|id| id.sub.as_str()),
                    execution_id,
                    agent_id: *agent_id,
                    tool_name: &tool_name,
                    arguments: &args,
                    security_context_name: &security_context.name,
                    conversation_id,
                    profile_id: run_chain.primary(),
                    contexts,
                    contract: own_contract.clone(),
                    profile_bounds: run_chain.bounds(),
                    run_approval,
                };
                let gated = approvals.gate_with_refusals_of(call, &refused_with).await;
                match gated {
                    Ok(GateOutcome::Proceed { approval_id }) => auto_allowed = Some(approval_id),
                    Ok(GateOutcome::Pending { result } | GateOutcome::Denied { result }) => {
                        self.publish_invocation_completed(
                            invocation_id,
                            execution_id,
                            *agent_id,
                            &result,
                            started_at,
                        );
                        return Ok(ToolInvocationResult::Direct(result));
                    }
                    Err(e @ ToolApprovalError::RequiresUser(_)) => {
                        self.publish_invocation_failed(
                            invocation_id,
                            execution_id,
                            *agent_id,
                            e.to_string(),
                        );
                        return Err(SealSessionError::ConfigurationError(e.to_string()));
                    }
                    Err(e) => {
                        let e = SealSessionError::InternalError(e.to_string());
                        self.publish_invocation_error(invocation_id, execution_id, *agent_id, &e);
                        return Err(e);
                    }
                }
            }
        }

        // ADR-126, Update of 2026-10-07 (2), clauses 3 and 3b: the
        // conversation a starting tool keeps in the run it starts.
        // A registration's consent card waits in the conversation of the
        // call that raised it, as the gate's own cards do.
        let registration_conversation = if matches!(
            tool_name.as_str(),
            "aegis.workflow.create" | "aegis.workflow.update"
        ) {
            self.conversation_of_call(execution_id, call_conversation)
                .await
                .gated
        } else {
            None
        };
        let started_conversation = if STARTING_TOOLS.contains(&tool_name.as_str()) {
            self.conversation_of_call(execution_id, call_conversation)
                .await
                .started
        } else {
            None
        };
        // A secret's write or delete, or a workload identity change (AEGIS
        // ADR-164, Update of 2026-12-16, item 1), let through by its
        // person's standing allow runs as an answered one does: from its
        // stored request, the write with the value held for it, the identity
        // change with every rule checked again.
        let allowed_stored_call = match (auto_allowed, &self.tool_approval_service) {
            (Some(approval_id), Some(approvals))
                if super::secrets::changes_a_secret(&tool_name)
                    || super::identity::identity_change(&tool_name).is_some() =>
            {
                let request = match caller_identity {
                    Some(identity) => approvals
                        .get_for_user(approval_id, tenant_id, &identity.sub)
                        .await
                        .map_err(|e| e.to_string()),
                    None => Err(format!("{tool_name} has no person to act as")),
                };
                Some(match request {
                    Ok(request) => match self.secret_call_on_approval(&request).await {
                        Some(answer) => answer,
                        None => self
                            .identity_call_on_approval(&request)
                            .await
                            .unwrap_or_else(|| {
                                Err(format!("{tool_name} changes no secret and no identity"))
                            }),
                    },
                    Err(e) => Err(e),
                })
            }
            _ => None,
        };
        let outcome = match allowed_stored_call {
            Some(answer) => Ok(ToolInvocationResult::Direct(match answer {
                Ok(value) => value,
                Err(sentence) => serde_json::json!({ "tool": tool_name, "error": sentence }),
            })),
            None => {
                apart(|| {
                    self.dispatch_after_gate_choosing(
                        agent_id,
                        execution_id,
                        tenant_scope,
                        &security_context,
                        tool_name,
                        args,
                        iteration_number,
                        tool_audit_history,
                        caller_identity,
                        invocation_id,
                        started_at,
                        call_contexts,
                        started_conversation.as_deref(),
                        &run_chain,
                        registration_conversation.as_deref(),
                    )
                })
                .await
            }
        };
        if let (Some(approval_id), Some(approvals)) = (auto_allowed, &self.tool_approval_service) {
            let recorded = match &outcome {
                Ok(ToolInvocationResult::Direct(value)) => Ok(value.clone()),
                Ok(ToolInvocationResult::DispatchRequired(_)) => {
                    Ok(serde_json::json!({"status": "dispatch_required"}))
                }
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = approvals.record_outcome(approval_id, &recorded).await {
                tracing::warn!(
                    approval_id = %approval_id,
                    error = %e,
                    "Failed to record the outcome of an auto-allowed tool call"
                );
            }
        }
        outcome
    }

    /// The dispatch stages after the approval gate (ADR-126 D2): the
    /// inner-loop judge, then edge, `aegis.*`, built-in, router and gateway
    /// dispatch. Called by [`Self::dispatch_tool_core`] for every call the
    /// gate lets through, and by the run of a stored call on its user's
    /// approval (`approvals.rs`), with the stored arguments and the choice
    /// the call was stored with (AEGIS ADR-126, Update of 2026-10-14, clause
    /// 2): `call_contexts`, its stored `contexts` or its stored profile's
    /// bindings, and `profile`, its stored `profile_id`.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_after_gate(
        &self,
        agent_id: &AgentId,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_scope: &TenantScope,
        security_context: &crate::domain::security_context::SecurityContext,
        tool_name: String,
        args: Value,
        iteration_number: u8,
        tool_audit_history: Vec<TrajectoryStep>,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        invocation_id: ToolInvocationId,
        started_at: Instant,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
        profile: &crate::domain::execution::ProfileChain,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        self.dispatch_after_gate_choosing(
            agent_id,
            execution_id,
            tenant_scope,
            security_context,
            tool_name,
            args,
            iteration_number,
            tool_audit_history,
            caller_identity,
            invocation_id,
            started_at,
            call_contexts,
            // ADR-126, Update of 2026-10-07 (2), clause 3c: a stored call
            // run on its user's approval starts with no conversation.
            None,
            // The stored profiles are the call's, as its `_meta.profile`
            // and its key's were (AEGIS ADR-140 D6, D12; Updates,
            // 2026-12-13).
            profile,
            // An approved call raises no card of its own.
            None,
        )
        .await
    }

    /// [`Self::dispatch_after_gate`] with a conversation's choices from the
    /// call's payload (AEGIS ADR-132 S7), handed to the gateway's acting
    /// identity.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_after_gate_choosing(
        &self,
        agent_id: &AgentId,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_scope: &TenantScope,
        security_context: &crate::domain::security_context::SecurityContext,
        tool_name: String,
        mut args: Value,
        iteration_number: u8,
        tool_audit_history: Vec<TrajectoryStep>,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        invocation_id: ToolInvocationId,
        started_at: Instant,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
        // The conversation a starting tool keeps in the run it starts (ADR-126,
        // Update of 2026-10-07 (2), clauses 3 and 3b); `None` for every other
        // tool, inside an execution with a record, and on an approved re-run.
        started_conversation: Option<&str>,
        // The profiles the call carries (the run's, else its
        // `_meta.profile`, bounded by its key's), which a starting tool
        // starts its run on (AEGIS ADR-140 D6; Updates, 2026-12-13), and
        // `aegis.schedule.create` takes as it takes `_meta.contexts`.
        run_chain: &crate::domain::execution::ProfileChain,
        // The conversation a card this call raises waits in (ADR-126,
        // Update of 2026-10-07 (2), clauses 2, 3 and 3d).
        gated_conversation: Option<&str>,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = &tenant_scope.authenticated_tenant;

        // --- Inner-Loop Semantic Pre-Execution Validation (ADR-049) ---
        // Agent lookup is optional — Zaru SEAL sessions use synthetic agent IDs
        // that don't correspond to registered agents. Skip the judge pipeline
        // when no agent manifest is available.
        let agent = self
            .agent_lifecycle
            .get_agent_visible(tenant_id, *agent_id)
            .await
            .ok();

        if let Some(ref agent) = agent {
            if let Some(exec_spec) = &agent.manifest.spec.execution {
                let should_skip_judge = self.tool_router.is_skip_judge(&tool_name).await;
                if should_skip_judge {
                    tracing::debug!(
                        tool_name = %tool_name,
                        "Inner-loop semantic judge skipped (skip_judge=true in node config for this tool)"
                    );
                } else if let Some(validation_pipeline) = &exec_spec.tool_validation {
                    for validator in validation_pipeline {
                        if let crate::domain::agent::ValidatorSpec::Semantic {
                            judge_agent,
                            criteria,
                            min_score,
                            min_confidence,
                            timeout_seconds,
                        } = validator
                        {
                            tracing::info!(
                                "Running inner-loop semantic validation for tool '{}' via judge '{}'",
                                tool_name,
                                judge_agent
                            );

                            let judge_id = self
                                .agent_lifecycle
                                .lookup_agent_visible_for_tenant(tenant_id, judge_agent)
                                .await
                                .map_err(|e| {
                                    SealSessionError::InternalError(format!(
                                        "Failed to lookup judge: {e}"
                                    ))
                                })?
                                .ok_or_else(|| {
                                    // The node's configured judge, not the caller's.
                                    SealSessionError::NotFound(format!(
                                        "Judge agent '{judge_agent}' not found"
                                    ))
                                    .answered(
                                        crate::domain::seal_session::CallerAnswer::Internal(
                                            crate::domain::seal_session::InternalFailure::Server,
                                        ),
                                    )
                                })?;

                            let worker_execution = self
                                .execution_service
                                .get_execution_unscoped(execution_id)
                                .await
                                .map_err(|e| {
                                    SealSessionError::InternalError(format!(
                                        "Inner-loop semantic judge: cannot read execution {execution_id}: {e}"
                                    ))
                                })?;
                            let execution_objective = Self::semantic_judge_task(
                                tenant_id,
                                execution_id,
                                worker_execution.input,
                                agent,
                            )
                            .await?;
                            let available_tools = self
                                .get_available_tools_for_agent(tenant_id, *agent_id)
                                .await
                                .unwrap_or_default()
                                .into_iter()
                                .map(|t| t.name)
                                .collect::<Vec<String>>();
                            let worker_mounts = self
                                .volume_registry
                                .find_all_by_execution(execution_id)
                                .into_iter()
                                .map(|ctx| ctx.mount_point.to_string_lossy().to_string())
                                .collect::<Vec<String>>();

                            let input = ExecutionInput {
                                intent: None,
                                input: Self::build_semantic_judge_payload(
                                    execution_id,
                                    execution_objective,
                                    &tool_name,
                                    &args,
                                    available_tools,
                                    worker_mounts,
                                    criteria,
                                    INNER_LOOP_VALIDATION_CONTEXT,
                                    iteration_number,
                                    &tool_audit_history,
                                ),
                                workspace_volume_id: None,
                                workspace_volume_mount_path: None,
                                workspace_remote_path: None,
                                workflow_execution_id: None,
                                attachments: Vec::new(),
                            };

                            // Start the single iteration judge as child execution
                            let exec_id = crate::application::dispatch_capability::as_judge(
                                self.execution_service.start_child_execution(
                                    judge_id,
                                    input,
                                    execution_id,
                                ),
                            )
                            .await
                            .map_err(|e| {
                                SealSessionError::InternalError(format!(
                                    "Failed to spawn judge child execution: {e}"
                                ))
                            })?;

                            let poll_interval_ms = JUDGE_POLL_INTERVAL_MS;
                            let timeout_ms = timeout_seconds.saturating_mul(1000);
                            let max_attempts = timeout_ms
                                .saturating_add(poll_interval_ms.saturating_sub(1))
                                / poll_interval_ms;
                            let mut attempts = 0;

                            loop {
                                if attempts >= max_attempts {
                                    self.publish_invocation_failed(
                                    invocation_id,
                                    execution_id,
                                    *agent_id,
                                    format!(
                                        "Inner-loop semantic judge '{judge_agent}' timed out after {timeout_seconds} seconds"
                                    ),
                                );
                                    return Err(SealSessionError::JudgeTimeout(format!(
                                        "Inner-loop semantic judge '{judge_agent}' timed out after {timeout_seconds} seconds."
                                    )));
                                }

                                let exec = self
                                    .execution_service
                                    .get_execution_for_tenant(tenant_id, exec_id)
                                    .await
                                    .map_err(|e| {
                                        SealSessionError::InternalError(format!(
                                            "Failed to get judge execution {exec_id}: {e}"
                                        ))
                                    })?;

                                match exec.status {
                                    crate::domain::execution::ExecutionStatus::Completed => {
                                        let last_iter =
                                            exec.iterations().last().ok_or_else(|| {
                                                SealSessionError::InternalError(
                                                    "Judge completed but has no iterations"
                                                        .to_string(),
                                                )
                                            })?;
                                        let output_str =
                                            last_iter.output.as_ref().ok_or_else(|| {
                                                SealSessionError::InternalError(
                                                    "Judge completed but has no output".to_string(),
                                                )
                                            })?;

                                        let json_str = extract_json_from_text(output_str)
                                            .unwrap_or_else(|| output_str.clone());
                                        let result: crate::domain::validation::GradientResult =
                                            serde_json::from_str(&json_str).map_err(|e| {
                                                SealSessionError::InternalError(format!(
                                                    "Failed to parse judge output: {e}"
                                                ))
                                            })?;

                                        if !(result.score >= *min_score
                                            && result.confidence >= *min_confidence)
                                        {
                                            self.publish_invocation_failed(
                                            invocation_id,
                                            execution_id,
                                            *agent_id,
                                            format!(
                                                "Inner-loop tool execution rejected by semantic judge \
                                                 (Score: {:.2}, criteria_min: {:.2}). Reasoning: {}",
                                                result.score, min_score, result.reasoning
                                            ),
                                        );
                                            return Err(SealSessionError::InternalError(format!(
                                                "Inner-loop tool execution rejected by semantic judge \
                                                 (Score: {:.2}, criteria_min: {:.2}). Reasoning: {}",
                                                result.score, min_score, result.reasoning,
                                            ))
                                            .answered(
                                                crate::domain::seal_session::CallerAnswer::JudgeRejected(format!(
                                                    "The semantic judge rejected this tool call \
                                                     (score {:.2}, minimum {:.2}): {}",
                                                    result.score, min_score, result.reasoning,
                                                )),
                                            ));
                                        }
                                        break;
                                    }
                                    crate::domain::execution::ExecutionStatus::Failed
                                    | crate::domain::execution::ExecutionStatus::Cancelled => {
                                        self.publish_invocation_failed(
                                        invocation_id,
                                        execution_id,
                                        *agent_id,
                                        "Inner-loop semantic judge execution failed or was cancelled"
                                            .to_string(),
                                    );
                                        return Err(SealSessionError::InternalError("Inner-loop semantic judge execution failed or was cancelled".to_string()));
                                    }
                                    _ => {
                                        tokio::time::sleep(std::time::Duration::from_millis(
                                            poll_interval_ms,
                                        ))
                                        .await;
                                        attempts += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        } // end if let Some(ref agent)
          // --- End Pre-Execution Validation ---

        // Helper closure to publish invocation events based on tool result.
        let publish_result = |result: &Result<ToolInvocationResult, SealSessionError>| match result
        {
            Ok(ToolInvocationResult::Direct(value)) => self.publish_invocation_completed(
                invocation_id,
                execution_id,
                *agent_id,
                value,
                started_at,
            ),
            Ok(ToolInvocationResult::DispatchRequired(_)) => self.publish_invocation_completed(
                invocation_id,
                execution_id,
                *agent_id,
                &serde_json::json!({"status":"dispatch_required"}),
                started_at,
            ),
            Err(e) => self.publish_invocation_error(invocation_id, execution_id, *agent_id, e),
        };

        // Tenant arg injection / enforcement happens per-handler via
        // `Self::enforce_tenant_arg(&mut args, tenant_scope)` so that any
        // caller-supplied `tenant_id` mismatching the authenticated scope is
        // rejected (ADR-097) instead of silently honored. The previous
        // `entry().or_insert_with(...)` shortcut was a leak: it accepted any
        // caller-supplied value without comparing it to the session tenant.

        // ADR-117 §D: edge dispatch pre-routing hook. Resolves four cases in
        // strict order before the standard aegis.* / builtin / MCP / SEAL
        // chain runs:
        //   1. args.target.edge_node_id          → DispatchToEdge
        //   2. args.target.edge_selector         → resolve → DispatchToEdge
        //                                          (singular) or fail with
        //                                          MultiTargetRequiresFleetTool
        //   3. tool descriptor `executor=="edge"` and tenant has exactly one
        //      connected edge → DispatchToEdge that node
        //   4. otherwise fall through to the existing routing.
        if let Some(edge_result) = apart(|| {
            self.try_dispatch_via_edge(
                &tool_name,
                &args,
                execution_id,
                caller_identity,
                security_context,
                tenant_scope,
            )
        })
        .await
        {
            publish_result(&edge_result);
            return edge_result;
        }

        // Built-in orchestrator aegis.* tool dispatch chain.
        let aegis_result = apart(|| {
            self.try_dispatch_aegis_tool(
                &tool_name,
                &mut args,
                execution_id,
                *agent_id,
                iteration_number,
                &tool_audit_history,
                security_context,
                caller_identity,
                tenant_scope,
                started_conversation,
                call_contexts,
                run_chain,
                gated_conversation,
            )
        })
        .await;
        if let Some(result) = aegis_result {
            publish_result(&result);
            return result;
        }

        // A mail tool acts for the call's person, under its run's choice
        // and grant (AEGIS ADR-125 D4, its Update of 2026-10-07 clause 7).
        let mail_call = if crate::application::tools::builtin_mail::is_mail_tool(&tool_name) {
            Some(crate::application::tools::MailCall {
                tools: self.mail_tools.as_deref(),
                acting: self
                    .mail_acting(
                        *agent_id,
                        execution_id,
                        tenant_id,
                        caller_identity,
                        call_contexts,
                    )
                    .await,
            })
        } else {
            None
        };

        // A calendar tool acts for the call's person, under its run's choice
        // and grant (AEGIS ADR-138 K5a).
        let calendar_call =
            if crate::application::tools::builtin_calendar::is_calendar_tool(&tool_name) {
                // A call of a tool that requires approval reaches here only
                // past the gate: its `etag` is the version its person
                // approved (AEGIS ADR-151 P3); any other call's is the
                // model's (ITEM-19).
                let mut acting = self
                    .calendar_acting(
                        *agent_id,
                        execution_id,
                        tenant_id,
                        caller_identity,
                        call_contexts,
                    )
                    .await;
                acting.approved = self.tool_router.requires_approval(&tool_name);
                Some(crate::application::tools::CalendarCall {
                    tools: self.calendar_tools.as_deref(),
                    acting,
                })
            } else {
                None
            };

        // Try invoking built-in tools (ADR-033, ADR-040, ADR-048)
        match apart(|| {
            crate::application::tools::try_invoke_builtin(
                &tool_name,
                &args,
                execution_id,
                &self.fsal,
                &self.volume_registry,
                &self.web_tool_port,
                &self.schema_registry,
                mail_call,
                calendar_call,
                Some(security_context),
            )
        })
        .await
        {
            Ok(crate::application::tools::BuiltinToolResult::Handled(result)) => {
                match &result {
                    ToolInvocationResult::Direct(value) => self.publish_invocation_completed(
                        invocation_id,
                        execution_id,
                        *agent_id,
                        value,
                        started_at,
                    ),
                    ToolInvocationResult::DispatchRequired(_) => self.publish_invocation_completed(
                        invocation_id,
                        execution_id,
                        *agent_id,
                        &serde_json::json!({"status":"dispatch_required"}),
                        started_at,
                    ),
                }
                return Ok(result);
            }
            Ok(crate::application::tools::BuiltinToolResult::NotBuiltin) => {} // Continue to dynamic routing
            Err(e) => {
                self.publish_invocation_error(invocation_id, execution_id, *agent_id, &e);
                return Err(e);
            }
        }

        // No builtin serves the tool: the SEAL gateway is the one path for an
        // external tool (AEGIS ADR-132 G1, G4). The orchestrator runs no MCP
        // server of its own, so nothing here answers for a tool it did not run.
        // What the gateway answers reaches the caller: its result, or its
        // refusal by code (H5), never a not-found in place of a refusal.
        let own_handover = self
            .own_mcp_call(
                tenant_id,
                security_context,
                caller_identity,
                &tool_name,
                &args,
            )
            .await?;
        let outcome = if let Some(handover) = own_handover {
            if let Some(map) = args.as_object_mut() {
                map.remove("_own_mcp_binding");
            }
            let acting = self
                .gateway_acting(
                    *agent_id,
                    execution_id,
                    tenant_id,
                    caller_identity,
                    call_contexts,
                )
                .await;
            apart(|| {
                self.invoke_own_mcp(
                    execution_id,
                    tenant_id,
                    &acting,
                    &tool_name,
                    args,
                    &handover,
                )
            })
            .await
        } else if self.seal_gateway_url.is_some() {
            let acting = self
                .gateway_acting(
                    *agent_id,
                    execution_id,
                    tenant_id,
                    caller_identity,
                    call_contexts,
                )
                .await;
            // A gated merge runs only while the pull request is the one its
            // card showed (AEGIS ADR-151).
            let as_shown = if tool_name == super::pull_requests::MERGE_TOOL
                && self.tool_router.requires_approval(&tool_name)
            {
                self.hold_merge_to_its_card(
                    execution_id,
                    tenant_id,
                    &acting,
                    &security_context.name,
                    &mut args,
                )
                .await
            } else {
                Ok(())
            };
            match as_shown {
                Ok(()) => {
                    apart(|| {
                        self.invoke_seal_gateway_internal_grpc(
                            execution_id,
                            &tool_name,
                            args,
                            tenant_id,
                            &acting,
                            &security_context.name,
                        )
                    })
                    .await
                }
                Err(e) => Err(e),
            }
        } else {
            Err(super::gateway::tool_not_found(&tool_name))
        };
        match outcome {
            Ok(value) => {
                self.publish_invocation_completed(
                    invocation_id,
                    execution_id,
                    *agent_id,
                    &value,
                    started_at,
                );
                Ok(ToolInvocationResult::Direct(value))
            }
            Err(e) => {
                // A tool nothing serves keeps the words its failure event has
                // always carried; any other failure carries its own.
                if let SealSessionError::Answered {
                    answer: crate::domain::seal_session::CallerAnswer::NotFound(_),
                    ..
                } = &e
                {
                    let message = format!("Tool not found: {tool_name}");
                    self.publish_invocation_failed(invocation_id, execution_id, *agent_id, message);
                } else {
                    self.publish_invocation_error(invocation_id, execution_id, *agent_id, &e);
                }
                Err(e)
            }
        }
    }

    /// Who a mail tool's call acts for (AEGIS ADR-125's Update of
    /// 2026-10-07 clause 7): the call's person, the calling agent and its
    /// workflow, the choice for `imap` (the execution record's `contexts`
    /// when the execution has a record, else the call's `_meta.contexts`),
    /// a set of any number of mailboxes (its Update of 2026-10-07 (2)), and
    /// whether the execution has a record.
    async fn mail_acting(
        &self,
        agent_id: AgentId,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_id: &TenantId,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
    ) -> crate::application::tools::builtin_mail::MailActing {
        // A record that cannot be read is held a run's, so the call's own
        // choices are not read (aegis-architecture ITEM-316).
        let has_execution_record = !matches!(
            self.execution_service
                .find_execution_unscoped(execution_id)
                .await,
            Ok(None)
        );
        // The same person, workflow and choices a remote server's call
        // carries (AEGIS ADR-132 S7, Zaru ADR-0055 D15).
        let acting = self
            .gateway_acting(
                agent_id,
                execution_id,
                tenant_id,
                caller_identity,
                call_contexts,
            )
            .await;
        crate::application::tools::builtin_mail::MailActing {
            tenant_id: tenant_id.clone(),
            user_id: acting.user_id,
            agent_id: acting.agent_id,
            workflow_id: acting.workflow_id,
            choice: acting
                .contexts
                .server(crate::application::tools::builtin_mail::MailActing::choice_key()),
            has_execution_record,
            tier: caller_identity.and_then(|identity| match &identity.identity_kind {
                crate::domain::iam::IdentityKind::ConsumerUser { zaru_tier, .. } => {
                    Some(zaru_tier.clone())
                }
                _ => None,
            }),
        }
    }

    /// Who a calendar tool's call acts for (AEGIS ADR-138 K5a, the mail
    /// tools' rule): the call's person, the calling agent and its workflow,
    /// the choice for `caldav` (the execution record's `contexts` when the
    /// execution has a record, else the call's `_meta.contexts`), and
    /// whether the execution has a record.
    async fn calendar_acting(
        &self,
        agent_id: AgentId,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_id: &TenantId,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
    ) -> crate::application::tools::builtin_calendar::CalendarActing {
        // A record that cannot be read is held a run's (ITEM-316).
        let has_execution_record = !matches!(
            self.execution_service
                .find_execution_unscoped(execution_id)
                .await,
            Ok(None)
        );
        let acting = self
            .gateway_acting(
                agent_id,
                execution_id,
                tenant_id,
                caller_identity,
                call_contexts,
            )
            .await;
        crate::application::tools::builtin_calendar::CalendarActing {
            tenant_id: tenant_id.clone(),
            user_id: acting.user_id,
            agent_id: acting.agent_id,
            workflow_id: acting.workflow_id,
            choice: acting
                .contexts
                .server(crate::application::tools::builtin_calendar::CalendarActing::choice_key()),
            has_execution_record,
            approved: false,
        }
    }

    /// The profiles a call carries, their person, and whether they are a
    /// run's (AEGIS ADR-140 D7; Updates, 2026-12-13): for an execution with
    /// a record, the record's `profile` and `profile_bounds` and initiating
    /// person; for a session with no record, the call's `_meta.profile` and
    /// the caller.
    async fn chain_of_call(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
        call_profile: Option<uuid::Uuid>,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<(crate::domain::execution::ProfileChain, Option<String>, bool), SealSessionError>
    {
        // A record that cannot be read refuses the call: the call's own
        // `_meta.profile` never stands in for the run's (ITEM-316).
        Ok(match self.execution_record(execution_id).await? {
            Some(execution) => (
                execution.input.profile_chain(),
                execution.initiating_user_sub.clone(),
                true,
            ),
            None => (
                crate::domain::execution::ProfileChain::of(call_profile, []),
                crate::application::execution::person_sub(caller_identity),
                false,
            ),
        })
    }

    /// Refuse a call of a starting or schedule-writing tool made inside a
    /// run when the `contexts` beside its input, or in it, name a binding
    /// the run's own did not choose for that server (Zaru ADR-0071 D3), with
    /// [`crate::application::execution::child_widens_sentence`]. A run on a
    /// profile whose record holds no `contexts` is bounded by its profiles
    /// alone, which are checked apart.
    async fn within_the_runs_choice(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
        run_chain: &crate::domain::execution::ProfileChain,
        tool_name: &str,
        args: &Value,
    ) -> Result<(), SealSessionError> {
        use crate::domain::execution::{ExecutionContexts, CONTEXTS_INPUT_KEY};
        if !STARTING_TOOLS.contains(&tool_name)
            && !matches!(tool_name, "aegis.schedule.create" | "aegis.schedule.update")
        {
            return Ok(());
        }
        let named: Vec<&Value> = [
            args.get(CONTEXTS_INPUT_KEY),
            args.get("input")
                .and_then(|input| input.get(CONTEXTS_INPUT_KEY)),
        ]
        .into_iter()
        .flatten()
        .collect();
        if named.is_empty() {
            return Ok(());
        }
        let Some(execution) = self.execution_record(execution_id).await? else {
            return Ok(());
        };
        if !run_chain.is_empty() && execution.input.input.get(CONTEXTS_INPUT_KEY).is_none() {
            return Ok(());
        }
        let names = &self.remote_tool_former_names;
        let held = names.execution_contexts(execution.input.contexts());
        for value in named {
            let chosen = names.execution_contexts(ExecutionContexts::from_value(Some(value)));
            if let Some((server, _)) = chosen.outside(&held).first() {
                return Err(SealSessionError::InvalidArguments(
                    crate::application::execution::child_widens_sentence(server),
                ));
            }
        }
        Ok(())
    }

    /// The bindings every profile of `chain` holds, each read as
    /// `person`'s (AEGIS ADR-140 D6; Updates, 2026-12-13).
    pub(super) async fn chain_contexts(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        chain: &crate::domain::execution::ProfileChain,
    ) -> Result<crate::domain::execution::ExecutionContexts, SealSessionError> {
        let mut held: Option<crate::domain::execution::ExecutionContexts> = None;
        for profile in chain.all() {
            let contexts = self.profile_contexts(tenant_id, person, profile).await?;
            held = Some(match held {
                Some(held) => held.narrowed_by(&contexts),
                None => contexts,
            });
        }
        Ok(held.unwrap_or_default())
    }

    /// `profile` as this call reads it: read once, its connections and its
    /// admission together, and kept for the rest of the call; outside a
    /// call, read each time. Bindings do not change within a call: its
    /// escalation is settled before either read, a gated call answers
    /// pending without waiting (its approved run is a new call), and a run
    /// it starts reads its profiles itself.
    async fn call_profile(
        profiles: &dyn crate::application::profile_service::RunProfiles,
        tenant_id: &TenantId,
        person: Option<&str>,
        profile: uuid::Uuid,
    ) -> Result<
        crate::application::profile_service::ProfileResolution,
        crate::application::profile_service::ProfileError,
    > {
        let key = (tenant_id.clone(), person.map(str::to_string), profile);
        let kept = CALL_PROFILES
            .try_with(|kept| kept.lock().unwrap().get(&key).cloned())
            .ok()
            .flatten();
        if let Some(read) = kept {
            return Ok(read);
        }
        let read = profiles.resolution_of(tenant_id, person, profile).await?;
        let _ = CALL_PROFILES.try_with(|kept| kept.lock().unwrap().insert(key, read.clone()));
        Ok(read)
    }

    /// A conversation call's `contexts` from its profile (AEGIS ADR-140 D6,
    /// D12): the profile's active bindings, read as `person`'s.
    pub(super) async fn profile_contexts(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        profile: uuid::Uuid,
    ) -> Result<crate::domain::execution::ExecutionContexts, SealSessionError> {
        use crate::application::profile_service::ProfileError;
        let profiles = self.run_profiles.as_ref().ok_or_else(|| {
            SealSessionError::InvalidArguments(
                crate::domain::profile::UNAVAILABLE_REFUSAL.to_string(),
            )
        })?;
        match Self::call_profile(profiles.as_ref(), tenant_id, person, profile).await {
            Ok(read) => Ok(crate::domain::execution::ExecutionContexts::from_value(
                Some(&Value::Object(self.resolve_former_contexts(read.contexts)?)),
            )),
            Err(ProfileError::NotFound) => Err(profile_gone()),
            Err(e) => Err(SealSessionError::InternalError(format!(
                "reading the call's profile failed: {e}"
            ))),
        }
    }

    /// AEGIS ADR-140 D7, for a call made on its person's answer: every
    /// profile of the call's run, its own and those that bound it, is asked
    /// for `tool_name` again, and the connections every one of them holds
    /// are read again. `Ok(None)` when the execution has no record or its
    /// run carries no profile; else what the profiles hold, for
    /// [`at_answer`]. `Err` carries the refusal's sentence: a profile that
    /// no longer lets the tool through, a record or a profile that cannot be
    /// read, or a tool whose connections the run chose and of which the
    /// profiles hold none now. The run's tree server takes the run's own
    /// token and is not asked for a connection.
    pub(super) async fn profiles_at_answer(
        &self,
        tenant_id: &TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        tool_name: &str,
    ) -> Result<Option<crate::domain::execution::ExecutionContexts>, String> {
        use crate::application::credential_service::{connection_key, no_profile_names_sentence};
        let execution = match self.execution_record(execution_id).await {
            Ok(Some(execution)) => execution,
            Ok(None) => return Ok(None),
            Err(e) => {
                tracing::warn!(
                    execution_id = %execution_id.0,
                    error = %e,
                    "The record of an answered call's run could not be read"
                );
                return Err(EXECUTION_RECORD_UNREADABLE.to_string());
            }
        };
        let chain = execution.input.profile_chain();
        if chain.is_empty() {
            return Ok(None);
        }
        let person = execution.initiating_user_sub.as_deref();
        for profile in chain.all() {
            if let Err(refused) = self
                .admit_by_profile(tenant_id, person, profile, tool_name, execution_id, None)
                .await
            {
                return Err(refused.sentence(true));
            }
        }
        let chosen = self
            .remote_tool_former_names
            .execution_contexts(execution.input.contexts());
        let tool = self.remote_tool_former_names.tool(tool_name);
        let key = connection_key(&tool, &self.remote_tool_servers)
            .filter(|key| chosen.is_filled(key) && self.run_tree_server() != Some(*key));
        let held = match self.chain_contexts(tenant_id, person, &chain).await {
            Ok(held) => held,
            Err(e) if key.is_some() => return Err(e.to_string()),
            // No connection of the tool's is at stake: the run is held to
            // none of its connections.
            Err(_) => Default::default(),
        };
        if let Some(key) = key {
            if !chosen.held_to(&held).is_filled(key) {
                return Err(no_profile_names_sentence(self.server_display_name(key)));
            }
        }
        Ok(Some(held))
    }

    /// AEGIS ADR-140 D2, D7: whether the run's profile lets `tool_name`
    /// through, read now; `Err` carries the refusal. A profile
    /// that can no longer be read (deleted, or not the person's) refuses
    /// every tool of `mail`, `calendar` and of each server the run chose
    /// bindings for (the reading R2).
    async fn admit_by_profile(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        profile: uuid::Uuid,
        tool_name: &str,
        execution_id: crate::domain::execution::ExecutionId,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
    ) -> Result<(), ProfileRefusal> {
        use crate::application::profile_service::ProfileError;
        let read = match self.run_profiles.as_ref() {
            Some(profiles) => Self::call_profile(profiles.as_ref(), tenant_id, person, profile)
                .await
                .map(|read| read.admission),
            None => Err(ProfileError::Refused(
                crate::domain::profile::UNAVAILABLE_REFUSAL.to_string(),
            )),
        };
        let unreadable = match read {
            Ok(admission) if self.profile_admits(&admission, tool_name) => {
                return self
                    .admit_by_choice(&admission, tool_name, execution_id, call_contexts)
                    .await;
            }
            Ok(admission) => {
                // P1: an aegis tool's refusal offers its grant.
                let access = if crate::domain::aegis_presets::is_aegis_tool(tool_name) {
                    let name = match self.run_profiles.as_ref() {
                        Some(profiles) => profiles.name_of(tenant_id, person, profile).await,
                        None => None,
                    };
                    Some(Box::new(crate::domain::aegis_presets::AegisAccess::new(
                        tool_name,
                        profile,
                        name,
                        !admission.tools.has_aegis_entry(),
                    )))
                } else {
                    None
                };
                return Err(ProfileRefusal::NotAdmitted(access));
            }
            Err(ProfileError::NotFound) => ProfileRefusal::Gone,
            Err(ProfileError::Refused(sentence)) => ProfileRefusal::Other(sentence),
            Err(e) => ProfileRefusal::Other(format!("reading the run's profile failed: {e}")),
        };
        let family = tool_name.split('.').next().unwrap_or(tool_name);
        let contexts = match self
            .execution_service
            .find_execution_unscoped(execution_id)
            .await
        {
            Ok(Some(execution)) => self
                .remote_tool_former_names
                .execution_contexts(execution.input.contexts()),
            Ok(None) => call_contexts.cloned().unwrap_or_default(),
            // A record that cannot be read governs the tool (ITEM-316).
            Err(_) => return Err(unreadable),
        };
        let governed = tool_name.contains('.')
            && (family == crate::application::profile_service::MAIL_FAMILY
                || family == crate::domain::aegis_presets::AEGIS_FAMILY
                || family == crate::application::profile_service::CALENDAR_FAMILY
                || self.own_server_family(tool_name).is_some()
                || contexts.servers().any(|(server, _)| server == family));
        if governed {
            Err(unreadable)
        } else {
            Ok(())
        }
    }

    /// Why a profile of `chain` does not let the own step of `run` call
    /// `tool_name`, read now as `person`'s; `None` when every one does (AEGIS
    /// ADR-140 D7; Updates, 2026-12-13). `contexts` are the run's choices.
    pub(super) async fn step_profile_refusal(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        chain: &crate::domain::execution::ProfileChain,
        tool_name: &str,
        run: crate::domain::execution::ExecutionId,
        contexts: &crate::domain::execution::ExecutionContexts,
    ) -> Option<String> {
        for profile in chain.all() {
            let Err(refused) = self
                .admit_by_profile(tenant_id, person, profile, tool_name, run, Some(contexts))
                .await
            else {
                continue;
            };
            if !matches!(refused, ProfileRefusal::NotAdmitted(_)) {
                return Some(refused.sentence(true));
            }
            let name = match self.run_profiles.as_ref() {
                Some(profiles) => profiles.name_of(tenant_id, person, profile).await,
                None => None,
            };
            return Some(step_not_in_profile(tool_name, name.as_deref()));
        }
        None
    }

    /// AEGIS ADR-140 D7, for a tool `admission` lets through: a run keeps the
    /// connections it chose at its start, so the profile's list decides their
    /// tools also when the profile no longer holds a connection of the family.
    /// A tool of no connection is let through without a read of the record.
    async fn admit_by_choice(
        &self,
        admission: &crate::application::profile_service::ProfileAdmission,
        tool_name: &str,
        execution_id: crate::domain::execution::ExecutionId,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
    ) -> Result<(), ProfileRefusal> {
        use crate::application::credential_service::connection_key;
        let tool = self.remote_tool_former_names.tool(tool_name);
        if connection_key(&tool, &self.remote_tool_servers).is_none() {
            return Ok(());
        }
        let chosen = match self
            .execution_service
            .find_execution_unscoped(execution_id)
            .await
        {
            Ok(Some(execution)) => self
                .remote_tool_former_names
                .execution_contexts(execution.input.contexts()),
            Ok(None) => call_contexts.cloned().unwrap_or_default(),
            // What the run chose is not known, so it is not let through.
            Err(_) => {
                return Err(ProfileRefusal::Other(
                    EXECUTION_RECORD_UNREADABLE.to_string(),
                ));
            }
        };
        if self.profile_admits_chosen(admission, &chosen, tool_name) {
            Ok(())
        } else {
            Err(ProfileRefusal::NotAdmitted(None))
        }
    }

    /// [`Self::profile_admits`] for a caller acting with the connections of
    /// `chosen`: a tool of one of them needs an entry of the profile's list,
    /// whether or not the profile still holds a connection of its family. A
    /// mailbox is chosen under `imap` and a calendar account under `caldav`.
    pub(super) fn profile_admits_chosen(
        &self,
        admission: &crate::application::profile_service::ProfileAdmission,
        chosen: &crate::domain::execution::ExecutionContexts,
        tool_name: &str,
    ) -> bool {
        use crate::application::credential_service::connection_key;
        if !self.profile_admits(admission, tool_name) {
            return false;
        }
        let tool = self.remote_tool_former_names.tool(tool_name);
        let of_chosen = connection_key(&tool, &self.remote_tool_servers)
            .is_some_and(|key| chosen.is_filled(key));
        !of_chosen
            || self
                .remote_tool_former_names
                .spellings(tool_name)
                .iter()
                .any(|tool| admission.tools.admits(tool))
    }

    /// A `contexts` map with each server read by its own name (Carbon
    /// Forge ADR-0198, Update of 2026-10-21, R3 step 1); a server named
    /// twice with a `null` beside a choice is refused before anything runs.
    pub(super) fn resolve_former_contexts(
        &self,
        map: serde_json::Map<String, Value>,
    ) -> Result<serde_json::Map<String, Value>, SealSessionError> {
        self.remote_tool_former_names
            .contexts(map)
            .map_err(SealSessionError::InvalidArguments)
    }

    /// Whether `admission` lets `tool_name` through (AEGIS ADR-140 D2, D7),
    /// the tool read by every name of its server (Carbon Forge ADR-0198,
    /// Update of 2026-10-21, R3 step 1): the profile governs it when it
    /// governs any of them, and its list admits it when a pattern admits
    /// any of them.
    pub(super) fn profile_admits(
        &self,
        admission: &crate::application::profile_service::ProfileAdmission,
        tool_name: &str,
    ) -> bool {
        // An own server's tool: the profile names its server, and its
        // allow-list admits the tool, as for every other family (ADR-158
        // Update of 2026-12-11; before it, the family alone admitted it).
        if self.own_server_family(tool_name).is_some() {
            let family = tool_name.split('.').next().unwrap_or(tool_name);
            return admission.families.iter().any(|have| have == family)
                && admission.tools.admits(tool_name);
        }
        let spellings = self.remote_tool_former_names.spellings(tool_name);
        let governed = spellings.iter().any(|tool| admission.governs(tool));
        !governed || spellings.iter().any(|tool| admission.tools.admits(tool))
    }

    /// The conversation of a call (AEGIS ADR-126, Update of 2026-10-07 (2),
    /// clauses 2, 3, 3a, 3b and 3d). For an execution with a record, the
    /// gate takes the record's `conversation_id` (a UUID string only) and a
    /// starting tool keeps none; for a session with no record (a
    /// conversation's call, or a record that cannot be read), both take the
    /// call's `_meta.conversation_id`.
    async fn conversation_of_call(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
        call_conversation: Option<&str>,
    ) -> CallConversation {
        match self
            .execution_service
            .get_execution_unscoped(execution_id)
            .await
        {
            // Clauses 3, 3a and 3b: a run's record names its conversation
            // for the gate; a start inside it keeps none.
            Ok(execution) => CallConversation {
                gated: execution.input.conversation_id().map(str::to_string),
                started: None,
            },
            // Clauses 2 and 3d: a session with no record, or a record that
            // cannot be read, takes the call's own.
            Err(_) => CallConversation {
                gated: call_conversation.map(str::to_string),
                started: call_conversation.map(str::to_string),
            },
        }
    }

    /// Attempt to dispatch an aegis.* tool by name. Returns `Some(result)` if
    /// the tool name matched an aegis.* handler, `None` if it should fall through
    /// to the builtin / gateway chain.
    #[allow(clippy::too_many_arguments)]
    /// `aegis.image.generate` (AEGIS ADR-143 I2): generate `count` images
    /// from `prompt` with the alias named, or the node's first image
    /// generation alias, and write each as a file. Inside an execution, to
    /// the execution's workspace volume at `/workspace/generated/<n>.<ext>`,
    /// each recorded as a produced file of the call's iteration; called out
    /// of band (a session whose execution has no record: a person's
    /// conversation), to the person's `chat-attachments` volume under
    /// `generated/`. Each file's extension follows the image's content type
    /// ([`generated_image_extension`]). The answer is `{files: [{volume_id,
    /// path, content_type, size_bytes}]}` and names no URL. Every refusal is
    /// answered before the provider is called.
    async fn invoke_aegis_image_generate_tool(
        &self,
        args: &Value,
        execution_id: crate::domain::execution::ExecutionId,
        iteration_number: u8,
        tenant_id: &TenantId,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let request = self.image_request(args)?;

        // Where the files go is settled before the provider is called.
        let in_run = self.execution_record(execution_id).await?.is_some();
        let target = if in_run {
            let Some(executions) = self.execution_repository.as_ref() else {
                return Err(SealSessionError::InternalError(
                    "image generation in a run is not configured on this node".to_string(),
                )
                .answered(crate::domain::seal_session::CallerAnswer::Internal(
                    crate::domain::seal_session::InternalFailure::Server,
                )));
            };
            let volume = self
                .volume_registry
                .find_by_execution_and_path(execution_id, "/workspace/generated")
                .or_else(|| {
                    self.volume_registry
                        .find_primary_workspace_by_execution(execution_id)
                })
                .ok_or_else(|| {
                    SealSessionError::NotFound(format!(
                        "No volume registered for execution {execution_id}"
                    ))
                    .answered(
                        crate::domain::seal_session::CallerAnswer::Internal(
                            crate::domain::seal_session::InternalFailure::Server,
                        ),
                    )
                })?;
            GeneratedTarget::Run {
                executions: executions.clone(),
                volume,
            }
        } else {
            let user_id =
                crate::application::execution::person_sub(caller_identity).ok_or_else(|| {
                    SealSessionError::InvalidArguments(
                        "image generation out of a run is for a person's conversation, and this call has no person".to_string(),
                    )
                })?;
            let (Some(files), Some(volumes)) = (
                self.file_operations_service.as_ref(),
                self.user_volume_service.as_ref(),
            ) else {
                return Err(SealSessionError::InternalError(
                    "image generation in a conversation is not configured on this node".to_string(),
                )
                .answered(crate::domain::seal_session::CallerAnswer::Internal(
                    crate::domain::seal_session::InternalFailure::Server,
                )));
            };
            let tier = caller_identity
                .and_then(|identity| match &identity.identity_kind {
                    crate::domain::iam::IdentityKind::ConsumerUser { zaru_tier, .. } => {
                        Some(zaru_tier.clone())
                    }
                    _ => None,
                })
                .unwrap_or(crate::domain::iam::ZaruTier::Free);
            GeneratedTarget::Person {
                files: files.clone(),
                volumes: volumes.clone(),
                user_id,
                tier,
            }
        };

        let generated = Self::generate_images(&request).await?;

        let mut answered = Vec::with_capacity(generated.images.len());
        match target {
            GeneratedTarget::Run { executions, volume } => {
                let produced = self
                    .write_generated_to_run(
                        &executions,
                        execution_id,
                        iteration_number,
                        &volume,
                        "/generated",
                        &generated.images,
                    )
                    .await?;
                for file in produced {
                    answered.push(serde_json::json!({
                        "volume_id": volume.volume_id.to_string(),
                        "path": file.path,
                        "content_type": file.content_type,
                        "size_bytes": file.size_bytes,
                    }));
                }
            }
            GeneratedTarget::Person {
                files,
                volumes,
                user_id,
                tier,
            } => {
                let volume_id = volumes
                    .find_or_provision_chat_attachments(tenant_id, &user_id, &tier)
                    .await
                    .map_err(|e| {
                        SealSessionError::InternalError(format!(
                            "the attachments volume failed: {e}"
                        ))
                        .answered(
                            crate::domain::seal_session::CallerAnswer::Internal(
                                crate::domain::seal_session::InternalFailure::Server,
                            ),
                        )
                    })?;
                let batch = uuid::Uuid::new_v4();
                for (i, image) in generated.images.iter().enumerate() {
                    let path = format!(
                        "generated/{batch}/{}.{}",
                        i + 1,
                        generated_image_extension(&image.content_type)
                    );
                    files
                        .write_file_for_tier(
                            &volume_id,
                            tenant_id,
                            &user_id,
                            &path,
                            &image.bytes,
                            &tier,
                        )
                        .await
                        .map_err(|e| match e {
                            crate::application::file_operations_service::FileOperationsError::FileTooLarge => {
                                SealSessionError::InvalidArguments(
                                    "a generated image is larger than your plan's file limit"
                                        .to_string(),
                                )
                            }
                            other => SealSessionError::InternalError(format!(
                                "saving a generated image failed: {other}"
                            ))
                            .answered(crate::domain::seal_session::CallerAnswer::Internal(
                    crate::domain::seal_session::InternalFailure::Server,
                )),
                        })?;
                    answered.push(serde_json::json!({
                        "volume_id": volume_id.to_string(),
                        "path": path,
                        "content_type": image.content_type,
                        "size_bytes": image.bytes.len(),
                    }));
                }
            }
        }
        let fetch = generated_fetch_sentence(&answered);
        Ok(ToolInvocationResult::Direct(
            serde_json::json!({ "files": answered, "fetch": fetch }),
        ))
    }

    /// What an image generation call asks for, every refusal answered
    /// before the provider is called (AEGIS ADR-143 I2): the prompt, the
    /// count (1 to 4, default 1), the size, and the alias named or the
    /// node's first image generation alias, with its provider.
    fn image_request(&self, args: &Value) -> Result<ImageRequest, SealSessionError> {
        use crate::domain::vision::IMAGE_COUNT_MAX;

        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "'prompt' is required: what the image shows".to_string(),
                )
            })?;
        let count = match args.get("count") {
            None | Some(Value::Null) => 1,
            Some(value) => value
                .as_u64()
                .filter(|n| (1..=u64::from(IMAGE_COUNT_MAX)).contains(n))
                .map(|n| n as u8)
                .ok_or_else(|| {
                    SealSessionError::InvalidArguments(format!("'count' is 1 to {IMAGE_COUNT_MAX}"))
                })?,
        };
        let size = args.get("size").and_then(Value::as_str).map(str::to_string);
        let aliases = self
            .image_generation
            .as_ref()
            .map(|models| models.image_generation_aliases())
            .unwrap_or_default();
        let Some(models) = self
            .image_generation
            .as_ref()
            .filter(|_| !aliases.is_empty())
        else {
            return Err(SealSessionError::InvalidArguments(
                crate::domain::vision::NO_IMAGE_GENERATION_MODEL.to_string(),
            ));
        };
        let alias = match args.get("alias").and_then(Value::as_str) {
            Some(alias) => alias.to_string(),
            None => aliases[0].clone(),
        };
        let provider = models.image_provider(&alias).ok_or_else(|| {
            SealSessionError::InvalidArguments(format!(
                "'{alias}' is not an image generation model; the image generation models are {}",
                aliases.join(", ")
            ))
        })?;
        Ok(ImageRequest {
            prompt: prompt.to_string(),
            count,
            size,
            alias,
            provider,
        })
    }

    /// Call the request's provider: a refusal of the request is the
    /// caller's, any other failure the provider's.
    async fn generate_images(
        request: &ImageRequest,
    ) -> Result<crate::domain::vision::ImageResponse, SealSessionError> {
        use crate::domain::vision::{ImageOptions, VisionError};
        request
            .provider
            .generate_image(
                &request.prompt,
                &ImageOptions {
                    size: request.size.clone(),
                    count: request.count,
                },
            )
            .await
            .map_err(|e| match e {
                VisionError::InvalidInput(message) => SealSessionError::InvalidArguments(format!(
                    "the image generation model refused the request: {message}"
                )),
                // A provider's rate limit, already retried by the adapter, is
                // told in the person's words under the upstream failure's
                // code, whose answer carries `Retry-After`: the tool error
                // codes have no rate-limit code of an upstream's own
                // (`RATE_LIMIT_EXCEEDED` is the caller's own policy limit).
                VisionError::RateLimit => SealSessionError::UpstreamUnavailable(
                    "The image model is busy; try again in a moment.".to_string(),
                ),
                other => SealSessionError::UpstreamUnavailable(format!(
                    "the image generation model '{}' failed: {other}",
                    request.alias
                )),
            })
    }

    /// Write `images` into `volume` under the volume-local directory `dir`
    /// (`/generated`, or a workflow step's `path`), numbered on from the
    /// files already there, and record each as a produced file of the
    /// execution's iteration `iteration_number`. Answers the files recorded.
    async fn write_generated_to_run(
        &self,
        executions: &Arc<dyn crate::domain::repository::ExecutionRepository>,
        execution_id: crate::domain::execution::ExecutionId,
        iteration_number: u8,
        volume: &crate::infrastructure::nfs::server::NfsVolumeContext,
        dir: &str,
        images: &[crate::domain::vision::Image],
    ) -> Result<Vec<crate::domain::execution::ProducedFile>, SealSessionError> {
        let produced = self.write_generated_files(volume, dir, images).await?;
        self.record_generated_files(executions, execution_id, iteration_number, produced.clone())
            .await?;
        Ok(produced)
    }

    /// Write each image into `volume` under `dir`, numbered on from the files
    /// already there, as the volume's execution or, for a volume of a
    /// workflow execution, as that workflow execution; recording nothing.
    async fn write_generated_files(
        &self,
        volume: &crate::infrastructure::nfs::server::NfsVolumeContext,
        dir: &str,
        images: &[crate::domain::vision::Image],
    ) -> Result<Vec<crate::domain::execution::ProducedFile>, SealSessionError> {
        let policy = &volume.policy;
        let first = self
            .fsal
            .readdir(
                volume.execution_id,
                volume.volume_id,
                dir,
                policy,
                None,
                None,
                volume.workflow_execution_id,
            )
            .await
            .map(|entries| entries.len())
            .unwrap_or(0)
            + 1;
        // A volume of a workflow execution is that execution's to write.
        let handle = match volume.workflow_execution_id {
            Some(run) => {
                crate::domain::fsal::AegisFileHandle::new_for_workflow(run, volume.volume_id, "/")
            }
            None => crate::domain::fsal::AegisFileHandle::new(
                volume.execution_id,
                volume.volume_id,
                "/",
            ),
        };
        let mut produced = Vec::with_capacity(images.len());
        for (i, image) in images.iter().enumerate() {
            let in_volume = format!(
                "{dir}/{}.{}",
                first + i,
                generated_image_extension(&image.content_type)
            );
            let write_failed = |e: crate::domain::fsal::FsalError| {
                SealSessionError::InternalError(format!("saving a generated image failed: {e}"))
                    .answered(crate::domain::seal_session::CallerAnswer::Internal(
                        crate::domain::seal_session::InternalFailure::Server,
                    ))
            };
            self.fsal
                .create_file(crate::domain::fsal::CreateFsalFileRequest {
                    execution_id: volume.execution_id,
                    volume_id: volume.volume_id,
                    path: &in_volume,
                    mode: crate::domain::storage::REGULAR_FILE_MODE,
                    policy,
                    emit_event: false,
                    caller_node_id: None,
                    host_node_id: None,
                    workflow_execution_id: volume.workflow_execution_id,
                })
                .await
                .map_err(write_failed)?;
            self.fsal
                .write(&handle, &in_volume, policy, 0, &image.bytes)
                .await
                .map_err(write_failed)?;
            produced.push(crate::domain::execution::ProducedFile {
                path: format!("/workspace{in_volume}"),
                size_bytes: image.bytes.len() as u64,
                content_type: image.content_type.clone(),
                volume_id: Some(volume.volume_id),
                path_in_volume: Some(in_volume),
                declared: true,
            });
        }
        Ok(produced)
    }

    /// The workflow interpreter's own image generation step (AEGIS ADR-143
    /// I5a): `aegis.image.generate`'s call for the workflow execution `run`.
    /// Generates `count` images (default 1) from the step's `prompt` and
    /// writes them into the workflow execution's volume under the step's
    /// `path` (default `generated/`). In a run with an agent execution, the
    /// volume is the one its latest agent execution mounted, and each image
    /// is recorded as a produced file of that execution, as the tool records
    /// a run's. In a run with none (an `image_generate` state before or
    /// without any Agent state), the volume is one the workflow execution
    /// owns (found, else made for it: `workflow_owned_volume`), and
    /// no produced file is recorded, there being no agent execution to
    /// record it on; the answer's `files` are the record. A refusal the tool
    /// would answer its caller (no image generation model, the count, the
    /// size, an empty prompt), a run whose record has ended, a run that
    /// carries the scopes of an API key without the tool's, and a run with
    /// no volume where none can be made are the answer's `sentence`, with no
    /// file written; a run with no record is
    /// [`ImageGenerateError::RunNotFound`]; a provider failure is
    /// [`ImageGenerateError::Failed`] in the provider's words.
    pub async fn run_image_generate(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        step: &ImageGenerateStep,
    ) -> Result<ImageGenerateAnswer, ImageGenerateError> {
        let refused = |sentence: String| ImageGenerateAnswer {
            files: Vec::new(),
            sentence: Some(sentence),
        };
        let mut args = serde_json::json!({ "prompt": step.prompt });
        if let Some(alias) = &step.alias {
            args["alias"] = serde_json::json!(alias);
        }
        if let Some(size) = &step.size {
            args["size"] = serde_json::json!(size);
        }
        if let Some(count) = step.count {
            args["count"] = serde_json::json!(count);
        }
        let request = match self.image_request(&args) {
            Ok(request) => request,
            Err(SealSessionError::InvalidArguments(sentence)) => return Ok(refused(sentence)),
            Err(other) => return Err(ImageGenerateError::Failed(step_failure(other))),
        };
        let dir = match step_directory(step.path.as_deref()) {
            Ok(dir) => dir,
            Err(sentence) => return Ok(refused(sentence.to_string())),
        };

        let runs =
            self.workflow_execution_repo
                .as_ref()
                .ok_or(ImageGenerateError::NotConfigured(
                    "the workflow execution store",
                ))?;
        let record = runs
            .find_by_id_for_tenant(tenant_id, crate::domain::execution::ExecutionId(run))
            .await
            .map_err(|e| ImageGenerateError::Failed(e.to_string()))?
            .ok_or_else(|| {
                ImageGenerateError::RunNotFound(format!("workflow execution {run} is not found"))
            })?;
        if matches!(
            record.status,
            crate::domain::execution::ExecutionStatus::Completed
                | crate::domain::execution::ExecutionStatus::Failed
                | crate::domain::execution::ExecutionStatus::Cancelled
        ) {
            return Ok(refused(STEP_RUN_HAS_ENDED.to_string()));
        }
        // aa ITEM-417: the step is held to the scopes the run carries.
        if let Some(held) = record.key_scopes.as_deref() {
            if let Err(sentence) =
                crate::domain::api_scope::ApiScope::run_may_call(held, "aegis.image.generate")
            {
                return Ok(refused(sentence));
            }
        }

        // Where the files go is settled before the provider is called.
        let executions = self
            .execution_repository
            .as_ref()
            .ok_or(ImageGenerateError::NotConfigured("the execution store"))?;
        let agent_execution = executions
            .find_by_workflow_execution_for_tenant(tenant_id, run)
            .await
            .map_err(|e| ImageGenerateError::Failed(e.to_string()))?
            .pop();
        let (volume, record_on) = match agent_execution {
            Some(execution) => match self.workflow_run_volume(&execution, run) {
                Some(volume) => (volume, Some(execution.id)),
                None => return Ok(refused(STEP_RUN_HAS_NO_VOLUME.to_string())),
            },
            None => match self.workflow_owned_volume(tenant_id, run).await {
                Some(volume) => (volume, None),
                None => return Ok(refused(STEP_RUN_HAS_NO_VOLUME.to_string())),
            },
        };

        let generated = match Self::generate_images(&request).await {
            Ok(generated) => generated,
            Err(SealSessionError::InvalidArguments(sentence)) => return Ok(refused(sentence)),
            Err(other) => return Err(ImageGenerateError::Failed(step_failure(other))),
        };
        let produced = match record_on {
            Some(execution_id) => {
                self.write_generated_to_run(
                    executions,
                    execution_id,
                    0,
                    &volume,
                    &dir,
                    &generated.images,
                )
                .await
            }
            None => {
                self.write_generated_files(&volume, &dir, &generated.images)
                    .await
            }
        }
        .map_err(|e| ImageGenerateError::Failed(step_failure(e)))?;
        Ok(ImageGenerateAnswer {
            files: produced
                .into_iter()
                .map(|file| GeneratedImageFile {
                    volume_id: volume.volume_id,
                    path: file
                        .path_in_volume
                        .as_deref()
                        .unwrap_or_default()
                        .trim_start_matches('/')
                        .to_string(),
                    content_type: file.content_type,
                    size_bytes: file.size_bytes,
                })
                .collect(),
            sentence: None,
        })
    }

    /// The workflow execution `run`'s workspace volume as its agent
    /// execution mounted it: the volume its record names, by the gateway's
    /// registration where there is one, else at the record's mount path;
    /// with no volume on the record, the execution's primary workspace
    /// registered for `run`.
    fn workflow_run_volume(
        &self,
        execution: &crate::domain::execution::Execution,
        run: uuid::Uuid,
    ) -> Option<crate::infrastructure::nfs::server::NfsVolumeContext> {
        let of_run = |ctx: &crate::infrastructure::nfs::server::NfsVolumeContext| {
            ctx.workflow_execution_id == Some(run)
        };
        let Some(volume_id) = execution.input.workspace_volume_id else {
            return self
                .volume_registry
                .find_primary_workspace_by_execution(execution.id)
                .filter(of_run);
        };
        self.volume_registry
            .lookup(volume_id)
            .filter(of_run)
            .or_else(|| {
                Some(crate::infrastructure::nfs::server::NfsVolumeContext {
                    execution_id: execution.id,
                    volume_id,
                    workflow_execution_id: Some(run),
                    run_repository: None,
                    container_uid: 1000,
                    container_gid: 1000,
                    policy: crate::domain::fsal::FsalAccessPolicy {
                        read: vec!["/**".to_string()],
                        write: vec!["/**".to_string()],
                    },
                    mount_point: execution
                        .input
                        .workspace_volume_mount_path
                        .clone()
                        .unwrap_or_else(|| PathBuf::from("/workspace")),
                    remote_path: execution
                        .input
                        .workspace_remote_path
                        .clone()
                        .unwrap_or_default(),
                })
            })
    }

    /// The volume the workflow execution `run` of `tenant_id` owns for its
    /// steps' files when no agent execution of it has mounted one: the
    /// volume registered with the gateway for `run` at `/workspace` and
    /// owned by `run`; else the run's own `workspace-<run>` volume in the
    /// store, owned by `run`; else one made for it by the volume service,
    /// owned by `run`, as a step's copy of its run's attachments is made.
    /// A volume found in the store or made is registered with the gateway
    /// for `run` at `/workspace`, so a later step finds it and the gateway
    /// serves it as the workflow execution's. `None`: none is found and none
    /// can be made (no volume service on this node, or its creation failed).
    async fn workflow_owned_volume(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Option<crate::infrastructure::nfs::server::NfsVolumeContext> {
        use crate::domain::volume::{StorageClass, VolumeOwnership, VolumeStatus};
        let owner = VolumeOwnership::workflow(run);
        let store = self.fsal.volume_repository();
        let the_runs = |volume: &crate::domain::volume::Volume| {
            volume.ownership == owner
                && &volume.tenant_id == tenant_id
                && matches!(
                    volume.status,
                    VolumeStatus::Available | VolumeStatus::Attached
                )
        };

        let mut registered: Vec<_> = self
            .volume_registry
            .list_volumes()
            .into_iter()
            .filter_map(|id| self.volume_registry.lookup(id))
            .filter(|ctx| {
                ctx.workflow_execution_id == Some(run)
                    && ctx.mount_point == std::path::Path::new(RUN_VOLUME_MOUNT)
            })
            .collect();
        registered.sort_by_key(|ctx| ctx.volume_id.to_string());
        for ctx in registered {
            if let Ok(Some(volume)) = store.find_by_id(ctx.volume_id).await {
                if the_runs(&volume) {
                    return Some(ctx);
                }
            }
        }

        let name = format!("workspace-{run}");
        let stored = match store.find_by_ownership(&owner).await {
            Ok(volumes) => volumes
                .into_iter()
                .find(|volume| volume.name == name && the_runs(volume)),
            Err(e) => {
                tracing::warn!(workflow_execution_id = %run, error = %e, "The volumes a run owns could not be read");
                None
            }
        };
        let volume = match stored {
            Some(volume) => volume,
            None => {
                let volumes = &self.user_volume_service.as_ref()?.volume_service;
                let made = async {
                    let id = volumes
                        .create_volume(
                            name,
                            tenant_id.clone(),
                            StorageClass::ephemeral_hours(24),
                            RUN_VOLUME_SIZE_MB,
                            owner,
                        )
                        .await?;
                    volumes.get_volume(id).await
                }
                .await;
                match made {
                    Ok(volume) => volume,
                    Err(e) => {
                        tracing::warn!(workflow_execution_id = %run, error = %e, "A run's volume for its generated images could not be made");
                        return None;
                    }
                }
            }
        };
        let mount_point = PathBuf::from(RUN_VOLUME_MOUNT);
        let registration = crate::application::nfs_gateway::VolumeRegistration {
            volume_id: volume.id,
            execution_id: crate::domain::execution::ExecutionId(run),
            workflow_execution_id: Some(run),
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: crate::domain::fsal::FsalAccessPolicy {
                read: vec!["/**".to_string()],
                write: vec!["/**".to_string()],
            },
            remote_path: volume
                .to_mount(
                    mount_point.clone(),
                    crate::domain::volume::AccessMode::ReadWrite,
                )
                .remote_path,
            mount_point,
        };
        self.volume_registry.register(registration);
        self.volume_registry.lookup(volume.id)
    }

    /// Record `produced` on the call's iteration of the execution, or on its
    /// current iteration where the call names none (a call over SEAL carries
    /// iteration 0).
    async fn record_generated_files(
        &self,
        executions: &Arc<dyn crate::domain::repository::ExecutionRepository>,
        execution_id: crate::domain::execution::ExecutionId,
        iteration_number: u8,
        produced: Vec<crate::domain::execution::ProducedFile>,
    ) -> Result<(), SealSessionError> {
        let record_failed = |e: String| {
            SealSessionError::InternalError(format!(
                "recording a generated image as a produced file failed: {e}"
            ))
            .answered(crate::domain::seal_session::CallerAnswer::Internal(
                crate::domain::seal_session::InternalFailure::Server,
            ))
        };
        let mut execution = executions
            .find_by_id_unscoped(execution_id)
            .await
            .map_err(|e| record_failed(e.to_string()))?
            .ok_or_else(|| record_failed(format!("no execution {execution_id}")))?;
        let iteration = if iteration_number == 0 {
            execution
                .iterations()
                .last()
                .map(|i| i.number)
                .ok_or_else(|| record_failed("the execution has no iteration".to_string()))?
        } else {
            iteration_number
        };
        execution
            .store_produced_files(iteration, produced)
            .map_err(|e| record_failed(e.to_string()))?;
        let tenant_id = execution.tenant_id.clone();
        executions
            .save_for_tenant(&tenant_id, &execution)
            .await
            .map_err(|e| record_failed(e.to_string()))
    }

    pub(super) async fn try_dispatch_aegis_tool(
        &self,
        tool_name: &str,
        args: &mut Value,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        iteration_number: u8,
        tool_audit_history: &[TrajectoryStep],
        security_context: &crate::domain::security_context::SecurityContext,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        tenant_scope: &TenantScope,
        started_conversation: Option<&str>,
        // A conversation's choices from the call's payload (AEGIS ADR-132
        // S7), which `aegis.schedule.create` takes when it carries none.
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
        run_chain: &crate::domain::execution::ProfileChain,
        // The conversation a gated call of this one waits in (AEGIS ADR-126,
        // Update of 2026-10-07 (2), clauses 2, 3 and 3d).
        gated_conversation: Option<&str>,
    ) -> Option<Result<ToolInvocationResult, SealSessionError>> {
        // ADR-126, Update of 2026-10-07 (2), clauses 3 and 3a: a starting
        // tool's handler keeps, from its `args`, only the conversation
        // written here; whatever the call itself wrote there is removed.
        if STARTING_TOOLS.contains(&tool_name) {
            super::context_args::put_conversation(args, started_conversation);
            // AEGIS ADR-140 D6; Updates, 2026-12-13: a start runs on the
            // profiles the call carries, and a profile it names itself is
            // bounded by them.
            super::context_args::give_profile(args, run_chain);
        }
        // A run or an agent started from a run or an agent, or a schedule
        // made or changed from one, says no more of who chose its input than
        // that one does (AEGIS ADR-164, zaru Q-127).
        if STARTING_TOOLS.contains(&tool_name)
            || matches!(
                tool_name,
                "aegis.workflow.create"
                    | "aegis.document.render"
                    | "aegis.schedule.create"
                    | "aegis.schedule.update"
            )
        {
            match self.called_from_a_run_of_unknown_input(execution_id).await {
                Ok(true) => super::context_args::say_input_unknown(tool_name, args),
                Ok(false) => {}
                Err(e) => return Some(Err(e)),
            }
        }
        // What an agent of a run of files that have not landed starts, the
        // renderer of a document and the judge of a goal included, is held as
        // that run is (`unlanded_runs.rs`).
        if STARTING_TOOLS.contains(&tool_name)
            || matches!(
                tool_name,
                "aegis.document.render"
                    | "aegis.goal.evaluate"
                    | "aegis.schedule.create"
                    | "aegis.schedule.update"
            )
        {
            let said = self.say_started_from(tenant_scope, execution_id, tool_name, args);
            if let Err(e) = said.await {
                return Some(Err(e));
            }
        }
        // AEGIS ADR-157 D2: the tenant's host state.
        if super::host_states::HOST_STATE_TOOLS.contains(&tool_name) {
            return Some(
                apart(|| {
                    self.invoke_aegis_host_state_tool(
                        tool_name,
                        args,
                        execution_id,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            );
        }
        // AEGIS ADR-157 D11: the tenant's provider states and its provider
        // registrations.
        if super::provider_states::PROVIDER_STATE_TOOLS.contains(&tool_name) {
            return Some(
                apart(|| {
                    self.invoke_aegis_provider_state_tool(
                        tool_name,
                        args,
                        execution_id,
                        agent_id,
                        caller_identity,
                        tenant_scope,
                        call_contexts,
                    )
                })
                .await,
            );
        }
        // The tenant's secrets: names listed, a write or delete only on its
        // person's answer.
        if super::secrets::SECRET_TOOLS.contains(&tool_name) {
            return Some(
                apart(|| self.invoke_aegis_secret_tool(tool_name, args, tenant_scope)).await,
            );
        }
        // AEGIS ADR-164 W2: the tenant's workload identities: listed, a
        // change only on its person's answer.
        if super::identity::IDENTITY_TOOLS.contains(&tool_name) {
            return Some(apart(|| self.invoke_aegis_identity_tool(tool_name, tenant_scope)).await);
        }
        // AEGIS ADR-157 D10: the tenant's spokes, daemon release and
        // bootstrap through a hub, and its hub rings.
        if super::edge_spokes::EDGE_SPOKE_TOOLS.contains(&tool_name)
            || super::edge_spokes::EDGE_RING_TOOLS.contains(&tool_name)
            || super::edge_spokes::EDGE_HOST_TOOLS.contains(&tool_name)
        {
            return Some(
                apart(|| {
                    self.invoke_aegis_edge_spoke_tool(
                        tool_name,
                        args,
                        execution_id,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            );
        }
        // AEGIS ADR-139 N11: the person's schedules.
        if super::schedules::SCHEDULE_TOOLS.contains(&tool_name) {
            return Some(
                apart(|| {
                    self.invoke_aegis_schedule_tool(
                        tool_name,
                        args,
                        execution_id,
                        caller_identity,
                        tenant_scope,
                        call_contexts,
                        run_chain,
                    )
                })
                .await,
            );
        }
        // Each tool's own future is made apart: this one awaits about ninety.
        match tool_name {
            "aegis.image.generate" => Some(
                apart(|| {
                    self.invoke_aegis_image_generate_tool(
                        args,
                        execution_id,
                        iteration_number,
                        &tenant_scope.authenticated_tenant,
                        caller_identity,
                    )
                })
                .await,
            ),
            "aegis.agent.create" => {
                // The calling agent's name reaches the generator's floor
                // (AEGIS ADR-005 O7d).
                let caller = self.calling_agent_name(tenant_scope, agent_id).await;
                Some(
                    apart(|| {
                        self.invoke_aegis_agent_create_tool(args, tenant_scope, caller.as_deref())
                    })
                    .await,
                )
            }
            "aegis.agent.update" => {
                let caller = self.calling_agent_name(tenant_scope, agent_id).await;
                Some(
                    apart(|| {
                        self.invoke_aegis_agent_update_tool(args, tenant_scope, caller.as_deref())
                    })
                    .await,
                )
            }
            "aegis.agent.archive" | "aegis.agent.unarchive" => Some(
                apart(|| self.invoke_aegis_agent_archive_tool(tool_name, args, tenant_scope)).await,
            ),
            "aegis.agent.versions" => {
                Some(apart(|| self.invoke_aegis_agent_versions_tool(args, tenant_scope)).await)
            }
            "aegis.agent.promote" | "aegis.agent.demote" => Some(
                apart(|| {
                    self.invoke_aegis_agent_scope_tool(
                        tool_name,
                        args,
                        caller_identity,
                        security_context,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.agent.generate" => Some(
                apart(|| {
                    self.invoke_aegis_agent_generate_tool(
                        args,
                        security_context,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.agent.export" => {
                Some(apart(|| self.invoke_aegis_agent_export_tool(args, tenant_scope)).await)
            }
            "aegis.agent.list" => {
                Some(apart(|| self.invoke_aegis_agent_list_tool(args, tenant_scope)).await)
            }
            "aegis.agent.logs" => Some(
                apart(|| self.invoke_aegis_agent_logs_tool(args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.workflow.archive" | "aegis.workflow.unarchive" => Some(
                apart(|| self.invoke_aegis_workflow_archive_tool(tool_name, args, tenant_scope))
                    .await,
            ),
            "aegis.workflow.versions" => {
                Some(apart(|| self.invoke_aegis_workflow_versions_tool(args, tenant_scope)).await)
            }
            "aegis.workflow.validate" => {
                Some(apart(|| self.invoke_aegis_workflow_validate_tool(args)).await)
            }
            "aegis.workflow.run" => {
                // The run it starts has the workload of the run it is called
                // from, also where the call is a person's session's.
                let mut scope = tenant_scope.clone();
                if scope.workload.is_none() {
                    match self.workload_behind_call(execution_id).await {
                        Ok(workload) => scope.workload = workload,
                        Err(e) => return Some(Err(e)),
                    }
                }
                Some(
                    apart(|| {
                        self.invoke_aegis_workflow_run_tool(
                            args,
                            security_context,
                            caller_identity,
                            &scope,
                        )
                    })
                    .await,
                )
            }
            "aegis.task.archive"
            | "aegis.task.unarchive"
            | "aegis.workflow.executions.archive"
            | "aegis.workflow.executions.unarchive" => Some(
                apart(|| {
                    self.invoke_run_archive_tool(
                        tool_name,
                        args,
                        execution_id,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.task.list" | "aegis.workflow.executions.list"
                if super::run_archive::asks_archived(args) =>
            {
                Some(
                    apart(|| {
                        self.invoke_archived_runs_tool(
                            tool_name,
                            args,
                            caller_identity,
                            tenant_scope,
                        )
                    })
                    .await,
                )
            }
            "aegis.workflow.executions.list" => Some(
                apart(|| self.invoke_aegis_workflow_execution_list_tool(args, tenant_scope)).await,
            ),
            "aegis.workflow.executions.get" => Some(
                apart(|| self.invoke_aegis_workflow_execution_get_tool(args, tenant_scope)).await,
            ),
            "aegis.workflow.status" => Some(match self.status_scope(args, tenant_scope).await {
                Ok(scope) => apart(|| self.invoke_aegis_workflow_status_tool(args, &scope)).await,
                Err(e) => Err(e),
            }),
            "aegis.workflow.generate" => Some(
                apart(|| {
                    self.invoke_aegis_workflow_generate_tool(args, caller_identity, tenant_scope)
                })
                .await,
            ),
            "aegis.workflow.logs" => {
                Some(apart(|| self.invoke_aegis_workflow_logs_tool(args, tenant_scope)).await)
            }
            "aegis.workflow.wait" => {
                Some(apart(|| self.invoke_aegis_workflow_wait_tool(args, tenant_scope)).await)
            }
            "aegis.workflow.cancel" => {
                Some(apart(|| self.invoke_aegis_workflow_cancel_tool(args, tenant_scope)).await)
            }
            "aegis.workflow.signal" => Some(
                apart(|| self.answer_gate_from(execution_id, args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.workflow.remove" => Some(
                apart(|| {
                    self.invoke_aegis_workflow_remove_tool(args, caller_identity, tenant_scope)
                })
                .await,
            ),
            "aegis.workflow.list" => {
                Some(apart(|| self.invoke_aegis_workflow_list_tool(args, tenant_scope)).await)
            }
            "aegis.workflow.promote" => Some(
                apart(|| {
                    self.invoke_aegis_workflow_promote_tool(
                        args,
                        caller_identity,
                        security_context,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.workflow.demote" => Some(
                apart(|| {
                    self.invoke_aegis_workflow_demote_tool(
                        args,
                        caller_identity,
                        security_context,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.workflow.export" => {
                Some(apart(|| self.invoke_aegis_workflow_export_tool(args, tenant_scope)).await)
            }
            "aegis.workflow.update" => Some(
                apart(|| {
                    self.invoke_aegis_workflow_update_tool(
                        args,
                        execution_id,
                        agent_id,
                        caller_identity,
                        &security_context.name,
                        gated_conversation,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.workflow.create" => Some(
                apart(|| {
                    self.invoke_aegis_workflow_create_tool(
                        args,
                        execution_id,
                        agent_id,
                        iteration_number,
                        tool_audit_history,
                        caller_identity,
                        &security_context.name,
                        gated_conversation,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.task.execute" => Some(
                apart(|| {
                    self.invoke_aegis_task_execute_tool(
                        args,
                        security_context,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.task.status" => Some(
                apart(|| self.invoke_aegis_task_status_tool(args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.task.wait" | "aegis.agent.wait" => Some(
                apart(|| self.invoke_aegis_task_wait_tool(args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.task.logs" => Some(
                apart(|| self.invoke_aegis_task_logs_tool(args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.task.list" => Some(
                apart(|| self.invoke_aegis_task_list_tool(args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.task.cancel" => {
                Some(apart(|| self.invoke_aegis_task_cancel_tool(args, tenant_scope)).await)
            }
            "aegis.task.remove" => Some(
                apart(|| self.invoke_aegis_task_remove_tool(args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.system.info" => Some(apart(|| self.invoke_aegis_system_info_tool()).await),
            "aegis.system.config" => Some(apart(|| self.invoke_aegis_system_config_tool()).await),
            "aegis.approval.status" => Some(
                apart(|| {
                    self.invoke_aegis_approval_status_tool(args, caller_identity, tenant_scope)
                })
                .await,
            ),
            // ── AEGIS ADR-131 goals ─────────────────────────────────────
            "aegis.goal.create" => Some(
                apart(|| self.invoke_aegis_goal_create_tool(args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.goal.evaluate" => Some(
                apart(|| {
                    self.invoke_aegis_goal_evaluate_tool(
                        args,
                        security_context,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.goal.status" => Some(
                apart(|| {
                    self.invoke_aegis_goal_status_tool(
                        args,
                        security_context,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.goal.cancel" => Some(
                apart(|| {
                    self.invoke_aegis_goal_cancel_tool(
                        args,
                        security_context,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            ),
            // ── ADR-117 Edge fleet system tools ────────────────────
            "aegis.edge.facts" => Some(
                apart(|| {
                    self.invoke_aegis_edge_facts_tool(
                        args,
                        execution_id,
                        caller_identity,
                        security_context,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.edge.fleet.list" => {
                Some(apart(|| self.invoke_aegis_edge_fleet_list_tool(args, tenant_scope)).await)
            }
            "aegis.edge.fleet.invoke" => Some(
                apart(|| {
                    self.invoke_aegis_edge_fleet_invoke_tool(
                        args,
                        execution_id,
                        caller_identity,
                        security_context,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.edge.fleet.cancel" => {
                Some(apart(|| self.invoke_aegis_edge_fleet_cancel_tool(args, tenant_scope)).await)
            }
            "aegis.tools.list" | "aegis.tools.search" => Some(
                apart(|| {
                    self.invoke_aegis_tools_discovery(
                        tool_name,
                        args,
                        security_context,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.agent.search" => Some(
                apart(|| {
                    self.invoke_aegis_agent_search_tool(
                        args,
                        security_context,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.workflow.search" => Some(
                apart(|| {
                    self.invoke_aegis_workflow_search_tool(
                        args,
                        security_context,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.execute.intent" => Some(
                apart(|| {
                    self.invoke_aegis_execute_intent_for_goal(
                        args,
                        security_context,
                        caller_identity,
                        tenant_scope,
                    )
                })
                .await,
            ),
            "aegis.execute.status" => {
                Some(apart(|| self.invoke_aegis_execute_status_tool(args, tenant_scope)).await)
            }
            "aegis.execute.wait" => {
                Some(apart(|| self.invoke_aegis_workflow_wait_tool(args, tenant_scope)).await)
            }
            "aegis.runtime.list" => Some(apart(|| self.invoke_aegis_runtime_list_tool(args)).await),
            // AEGIS ADR-135 D6: a document rendered by the renderer's fixed
            // program, answered as the file it produced.
            "aegis.document.render" => Some(
                apart(|| {
                    self.invoke_aegis_document_render_tool(args, caller_identity, tenant_scope)
                })
                .await,
            ),

            // ── File operations (aegis.file.*) ─────────────────────────
            "aegis.file.list" => Some(
                apart(|| self.invoke_aegis_file_list(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.file.read" => Some(
                apart(|| self.invoke_aegis_file_read(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.file.write" => Some(
                apart(|| self.invoke_aegis_file_write(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.file.delete" => Some(
                apart(|| self.invoke_aegis_file_delete(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.file.mkdir" => Some(
                apart(|| self.invoke_aegis_file_mkdir(args, caller_identity, tenant_scope)).await,
            ),

            // ── Volume operations (aegis.volume.*) ─────────────────────
            "aegis.volume.create" => Some(
                apart(|| self.invoke_aegis_volume_create(args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.volume.delete" => Some(
                apart(|| self.invoke_aegis_volume_delete(args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.volume.list" => Some(
                apart(|| self.invoke_aegis_volume_list(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.volume.quota" => Some(
                apart(|| self.invoke_aegis_volume_quota(args, caller_identity, tenant_scope)).await,
            ),

            // ── Git operations (aegis.git.*) ───────────────────────────
            "aegis.git.clone" => Some(
                apart(|| {
                    self.invoke_aegis_git_clone(args, caller_identity, tenant_scope, execution_id)
                })
                .await,
            ),
            "aegis.git.commit" => Some(
                apart(|| {
                    self.invoke_aegis_git_commit(args, caller_identity, tenant_scope, execution_id)
                })
                .await,
            ),
            "aegis.git.delete" => Some(
                apart(|| self.invoke_aegis_git_delete(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.git.diff" => Some(
                apart(|| {
                    self.invoke_aegis_git_diff(args, caller_identity, tenant_scope, execution_id)
                })
                .await,
            ),
            "aegis.git.land" => Some(
                apart(|| {
                    self.invoke_aegis_git_land(args, caller_identity, tenant_scope, execution_id)
                })
                .await,
            ),
            "aegis.git.list" => Some(
                apart(|| self.invoke_aegis_git_list(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.git.push" => Some(
                apart(|| {
                    self.invoke_aegis_git_push(args, caller_identity, tenant_scope, execution_id)
                })
                .await,
            ),
            "aegis.git.refresh" => Some(
                apart(|| self.invoke_aegis_git_refresh(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.git.status" => Some(
                apart(|| {
                    self.invoke_aegis_git_status(args, caller_identity, tenant_scope, execution_id)
                })
                .await,
            ),

            // ── Script operations (aegis.script.*) ─────────────────────
            "aegis.script.delete" => Some(
                apart(|| self.invoke_aegis_script_delete(args, caller_identity, tenant_scope))
                    .await,
            ),
            "aegis.script.get" => Some(
                apart(|| self.invoke_aegis_script_get(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.script.list" => Some(
                apart(|| self.invoke_aegis_script_list(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.script.save" => Some(
                apart(|| self.invoke_aegis_script_save(args, caller_identity, tenant_scope)).await,
            ),
            "aegis.script.update" => Some(
                apart(|| self.invoke_aegis_script_update(args, caller_identity, tenant_scope))
                    .await,
            ),

            "aegis.execution.file" => {
                let tenant_id = match Self::enforce_tenant_arg(args, tenant_scope) {
                    Ok(id) => id,
                    Err(e) => return Some(Err(e)),
                };
                match &self.file_operations_service {
                    Some(svc) => Some(
                        crate::application::tools::builtin_execution_file::invoke_execution_file_tool(
                            svc,
                            &tenant_id,
                            self.reader_of_kept_files(tenant_scope, execution_id, caller_identity)
                                .await,
                            args,
                        )
                        .await,
                    ),
                    None => Some(Err(SealSessionError::InternalError(
                        "aegis.execution.file: file operations service not configured".to_string(),
                    )
                    .answered(crate::domain::seal_session::CallerAnswer::Internal(crate::domain::seal_session::InternalFailure::Unavailable)))),
                }
            }
            "aegis.attachment.read" => {
                let tenant_id = match Self::enforce_tenant_arg(args, tenant_scope) {
                    Ok(id) => id,
                    Err(e) => return Some(Err(e)),
                };
                match &self.file_operations_service {
                    Some(svc) => Some(
                        apart(|| {
                            super::attachments::invoke_aegis_attachment_read_tool(
                                svc,
                                &tenant_id,
                                caller_identity.map(|identity| identity.sub.as_str()),
                                args,
                            )
                        })
                        .await,
                    ),
                    None => Some(Err(SealSessionError::InternalError(
                        "aegis.attachment.read: file operations service not configured".to_string(),
                    )
                    .answered(
                        crate::domain::seal_session::CallerAnswer::Internal(
                            crate::domain::seal_session::InternalFailure::Unavailable,
                        ),
                    ))),
                }
            }
            _ => None,
        }
    }

    /// ADR-117 §D: edge dispatch pre-routing hook.
    ///
    /// Returns `Some(result)` when the tool was dispatched (or rejected) via
    /// the EdgeRouter, `None` to fall through to the standard routing chain.
    ///
    /// Decision order (strict):
    ///   1. `args.target.edge_node_id` set → DispatchToEdge that node.
    ///   2. `args.target.edge_selector` set → resolve via EdgeFleetResolver.
    ///       - exactly 1 match → DispatchToEdge that node.
    ///       - >1 matches → reject with `MultiTargetRequiresFleetTool` (single-target path; fleet calls go through `aegis.edge.fleet.invoke`).
    ///   3. tool descriptor `executor=="edge"` and tenant has exactly one
    ///      connected edge → DispatchToEdge that node.
    ///   4. fall through.
    ///
    /// Once a host is chosen, an agent of a narrowed run is refused.
    pub(super) async fn try_dispatch_via_edge(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
        execution_id: crate::domain::execution::ExecutionId,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        security_context: &crate::domain::security_context::SecurityContext,
        tenant_scope: &TenantScope,
    ) -> Option<Result<ToolInvocationResult, SealSessionError>> {
        use crate::application::edge::fleet::answered_output::AnsweredOutput;
        // A fleet tool is the controller's, whatever `target` it names.
        if crate::infrastructure::tool_router::runs_on_the_controller(tool_name) {
            return None;
        }
        let dispatcher = self.edge_dispatcher.as_ref()?;
        let resolver = self.edge_resolver.as_ref()?;

        let tenant = &tenant_scope.authenticated_tenant;

        // Steps 1 and 2 — the host the call names, by its id or a selector.
        let named = match Self::host_named_by(resolver, tenant, args).await {
            Some(Ok(node)) => Some(node),
            Some(Err(e)) => return Some(Err(e)),
            None => None,
        };

        let resolved_node: Option<crate::domain::shared_kernel::NodeId> = if named.is_some() {
            named
        } else {
            // Step 3 — implicit single-edge tenant for executor=="edge" tools.
            let advertises_edge = self.tool_advertises_edge_executor(tool_name).await;
            if advertises_edge {
                match resolver
                    .resolve(tenant, &crate::domain::edge::EdgeTarget::All)
                    .await
                {
                    Ok(nodes) if nodes.len() == 1 => Some(nodes[0]),
                    Ok(_) => None, // ambiguous; fall through to other routing
                    Err(_) => None,
                }
            } else {
                None
            }
        };

        let node_id = resolved_node?;

        // Whatever the tool, an agent of a narrowed run sends nothing to a
        // host: it would run outside the run's network (AEGIS ADR-169).
        let on_a_host = format!("{tool_name} on an enrolled host");
        if let Some(sentence) = self
            .refused_when_narrowed(tenant, execution_id, &on_a_host)
            .await
        {
            return Some(Err(SealSessionError::InvalidArguments(sentence.clone())
                .answered(CallerAnswer::RunNetworkNarrowed(sentence))));
        }

        let answered = match AnsweredOutput::new(tool_name, args, 1) {
            Ok(answered) => answered,
            Err(e) => return Some(Err(edge_refusal("edge dispatch", e.into()))),
        };

        // Build args struct.
        let args_struct: prost_types::Struct =
            match crate::application::edge::json_value_to_prost_struct(args.clone()) {
                Ok(s) => s,
                Err(e) => {
                    return Some(Err(SealSessionError::MalformedPayload(format!(
                        "args must be a JSON object for edge dispatch: {e}"
                    ))));
                }
            };

        let dispatch_req = crate::application::edge::dispatch_to_edge::DispatchRequest {
            node_id,
            tenant_id: tenant.clone(),
            tool_name: tool_name.to_string(),
            args: args_struct,
            security_context_name: security_context.name.clone(),
            user_seal_envelope: caller_envelope(
                execution_id,
                caller_identity,
                tenant,
                &security_context.name,
            ),
            deadline: std::time::Duration::from_secs(60),
            stop_if_abandoned: false,
        };

        match dispatcher.dispatch(dispatch_req).await {
            Ok(result) => {
                let whole = answered.may_be_structured() && result.structured_result.is_some();
                let told = |stream: &[u8]| {
                    let text = String::from_utf8_lossy(stream);
                    if whole {
                        text.into_owned()
                    } else {
                        answered.stream(&text)
                    }
                };
                Some(Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "ok": result.ok,
                    "exit_code": result.exit_code,
                    "stdout": told(&result.stdout),
                    "stderr": told(&result.stderr),
                    "error_kind": answered.error(&result.error_kind),
                    "error_message": answered.error(&result.error_message),
                }))))
            }
            Err(e) => Some(Err(edge_refusal("edge dispatch", e))),
        }
    }

    /// `aegis.edge.fleet.list` — resolve an EdgeTarget and return matched +
    /// skipped lists without dispatching.
    async fn invoke_aegis_edge_fleet_list_tool(
        &self,
        args: &Value,
        tenant_scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let resolver = self.edge_resolver.as_ref().ok_or_else(|| {
            SealSessionError::InternalError(
                "edge fleet not configured on this orchestrator".to_string(),
            )
            .answered(crate::domain::seal_session::CallerAnswer::Internal(
                crate::domain::seal_session::InternalFailure::Unavailable,
            ))
        })?;
        let target_value = args
            .get("target")
            .ok_or_else(|| SealSessionError::MalformedPayload("missing target".to_string()))?;
        let target: crate::domain::edge::EdgeTarget = serde_json::from_value(target_value.clone())
            .map_err(|e| SealSessionError::MalformedPayload(format!("target parse: {e}")))?;
        let resolved = resolver
            .resolve(&tenant_scope.authenticated_tenant, &target)
            .await
            .map_err(|e| edge_refusal("resolve", e))?;
        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "resolved": resolved.iter().map(|n| n.to_string()).collect::<Vec<_>>(),
            "skipped": Vec::<serde_json::Value>::new(),
        })))
    }

    /// `aegis.edge.fleet.invoke` — multi-target reverse-RPC dispatch via
    /// `FleetDispatcher::spawn`, under the dispatch policy the call names (as
    /// the REST route takes it), with an inner envelope attesting the caller.
    /// Answers once the run ends: each host's outcome, the hosts skipped, and
    /// the reason when the run was cancelled.
    pub(super) async fn invoke_aegis_edge_fleet_invoke_tool(
        &self,
        args: &Value,
        execution_id: crate::domain::execution::ExecutionId,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        security_context: &crate::domain::security_context::SecurityContext,
        tenant_scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        use crate::application::edge::fleet::answered_output::AnsweredOutput;
        use crate::application::edge::fleet::dispatcher::FleetEvent;
        let resolver = self.edge_resolver.as_ref().ok_or_else(|| {
            SealSessionError::InternalError(
                "edge fleet not configured on this orchestrator".to_string(),
            )
            .answered(crate::domain::seal_session::CallerAnswer::Internal(
                crate::domain::seal_session::InternalFailure::Unavailable,
            ))
        })?;
        let dispatcher = self.edge_fleet_dispatcher.as_ref().ok_or_else(|| {
            SealSessionError::InternalError("edge fleet dispatcher not configured".to_string())
                .answered(crate::domain::seal_session::CallerAnswer::Internal(
                    crate::domain::seal_session::InternalFailure::Unavailable,
                ))
        })?;

        let target_value = args
            .get("target")
            .ok_or_else(|| SealSessionError::MalformedPayload("missing target".to_string()))?;
        let target: crate::domain::edge::EdgeTarget = serde_json::from_value(target_value.clone())
            .map_err(|e| SealSessionError::MalformedPayload(format!("target parse: {e}")))?;
        let tool_name = args
            .get("tool_name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| SealSessionError::MalformedPayload("missing tool_name".to_string()))?
            .to_string();
        let choice: crate::domain::edge_fleet::FleetPolicyChoice =
            serde_json::from_value(args.clone())
                .map_err(|e| SealSessionError::MalformedPayload(format!("policy: {e}")))?;
        let inner_args = args.get("args").cloned().unwrap_or(serde_json::json!({}));
        let args_struct: prost_types::Struct =
            crate::application::edge::json_value_to_prost_struct(inner_args.clone())
                .map_err(|e| SealSessionError::MalformedPayload(format!("args: {e}")))?;

        let tenant = &tenant_scope.authenticated_tenant;
        // ADR-157 clause 29: a command or a checkout on a host whose own edge
        // is away goes through the host's live hub; any other tool runs only
        // on a host's own edge. A call its person approved reaches only the
        // hosts its card named.
        use crate::application::host_state_service::{reach_on_card, CardRefusal};
        let stored = args.get(super::host_states::APPROVED_HOSTS);
        let card = super::fleet_contexts::card_of(tenant_scope.card_answered, stored)
            .map_err(SealSessionError::InvalidArguments)?;
        let reach = reach_on_card(resolver, tenant, &target, &tool_name, card.as_deref())
            .await
            .map_err(|e| match e {
                CardRefusal::Unreached(why) => unreached_refusal(why),
                CardRefusal::NotApproved(why) => SealSessionError::InvalidArguments(why),
            })?;
        let host_states = self.host_state_service.as_ref();
        if host_states.is_none() && !reach.through.is_empty() {
            return Err(SealSessionError::InternalError(
                "a host behind a hub is not reached from this orchestrator".to_string(),
            )
            .answered(crate::domain::seal_session::CallerAnswer::Internal(
                crate::domain::seal_session::InternalFailure::Unavailable,
            )));
        }
        let behind_hubs = reach.through.iter().map(|s| s.daemon.unwrap_or(s.id));
        let resolved: Vec<crate::domain::shared_kernel::NodeId> =
            reach.own.iter().copied().chain(behind_hubs).collect();
        let answered = AnsweredOutput::new(
            &tool_name,
            args.get("args").unwrap_or(&Value::Null),
            resolved.len(),
        )
        .map_err(|e| edge_refusal("edge dispatch", e.into()))?;

        // The caller may name the run's id, so it can cancel the run while
        // this call waits for it.
        let fleet_command_id = match args.get("fleet_command_id") {
            None | Some(Value::Null) => crate::domain::cluster::FleetCommandId::new(),
            Some(named) => named
                .as_str()
                .and_then(|id| uuid::Uuid::parse_str(id).ok())
                .map(crate::domain::cluster::FleetCommandId)
                .ok_or_else(|| {
                    SealSessionError::MalformedPayload(
                        "fleet_command_id must be a UUID".to_string(),
                    )
                })?,
        };
        let policy = crate::domain::cluster::FleetDispatchPolicy::from_choice(&choice)
            .map_err(SealSessionError::InvalidArguments)?;
        let inv = crate::application::edge::fleet::dispatcher::FleetInvocation {
            fleet_command_id,
            tenant_id: tenant.clone(),
            tool_name: tool_name.clone(),
            args: args_struct,
            security_context_name: security_context.name.clone(),
            user_seal_envelope: caller_envelope(
                execution_id,
                caller_identity,
                tenant,
                &security_context.name,
            ),
            resolved: reach.own.clone(),
            policy: policy.clone(),
        };
        let fleet_id = inv.fleet_command_id.0.to_string();
        // The run is answered once it ends, as the REST route streams it.
        // None is started where every host is behind a hub: its events end
        // at once.
        let mut events = if reach.own.is_empty() {
            tokio::sync::mpsc::channel(1).1
        } else {
            dispatcher.clone().try_spawn(inv).await.ok_or_else(|| {
                SealSessionError::InvalidArguments(format!(
                    "a fleet run {fleet_id} is already in flight"
                ))
            })?
        };
        let mut hosts = Vec::new();
        let mut skipped = Vec::new();
        let mut cancelled = None;
        while let Some(event) = events.recv().await {
            match event {
                FleetEvent::Started { skipped: s, .. } => {
                    skipped = s
                        .into_iter()
                        .map(|(node, why)| serde_json::json!({ "node_id": node.to_string(), "reason": why }))
                        .collect();
                }
                FleetEvent::NodeCompleted {
                    node_id,
                    ok,
                    exit_code,
                    error_kind,
                    error_message,
                    result,
                    stdout,
                    stderr,
                } => {
                    let mut host = serde_json::json!({
                        "node_id": node_id.to_string(),
                        "ok": ok,
                        "exit_code": exit_code,
                    });
                    let result = result.filter(|_| answered.may_be_structured());
                    let whole = result.is_some();
                    if let Some(result) = result {
                        host["result"] = result;
                    }
                    for (name, text) in [("stdout", stdout), ("stderr", stderr)] {
                        if whole && !text.is_empty() {
                            host[name] = serde_json::json!(text);
                        } else if !text.is_empty() {
                            host[name] = serde_json::json!(answered.stream(&text));
                        }
                    }
                    if !ok {
                        let why = error_message.or(error_kind);
                        let why = why.as_deref().unwrap_or("failed");
                        host["error"] = serde_json::json!(answered.error(why));
                    }
                    hosts.push(host);
                }
                FleetEvent::Cancelled { reason } => cancelled = Some(reason),
                FleetEvent::Done { .. } => break,
                _ => {}
            }
        }
        // The hosts behind hubs, after the others and one at a time, under
        // the same context, attestation, deadline and failure policy. Each
        // record names its hub.
        let stops = |failed: usize| match &policy.failure_policy {
            crate::domain::edge_fleet::FailurePolicy::FailFast => failed > 0,
            crate::domain::edge_fleet::FailurePolicy::ContinueOnError => false,
            crate::domain::edge_fleet::FailurePolicy::StopAfter(most) => failed >= *most,
        };
        let principal = crate::application::host_state_service::HostStatePrincipal::Attested {
            principal: caller_identity
                .map(|identity| identity.sub.clone())
                .unwrap_or_else(|| format!("execution:{execution_id}")),
            via: "seal_session",
            reference: execution_id.to_string(),
        };
        for spoke in &reach.through {
            let Some(host_states) = host_states else {
                break;
            };
            let failed = hosts.iter().filter(|h| h["ok"] != true).count();
            if cancelled.is_some() || stops(failed) {
                let node = spoke.daemon.unwrap_or(spoke.id).to_string();
                let reason = "not run: the run stopped before this host";
                skipped.push(serde_json::json!({ "node_id": node, "reason": reason }));
                continue;
            }
            let ran = host_states
                .run_through_hub(
                    tenant,
                    spoke,
                    &tool_name,
                    &inner_args,
                    &security_context.name,
                    policy.per_target_deadline,
                    &principal,
                )
                .await;
            let ok = ran.run.ok;
            let mut host = serde_json::json!({
                "node_id": ran.run.node_id,
                "ok": ok,
                "exit_code": ran.exit_code,
                "hub": ran.hub.to_string(),
            });
            if let Some(route) = ran.run.route {
                host["route"] = serde_json::json!(route);
            }
            let mut report = ran.run.report;
            let told = report.as_mut().and_then(Value::as_object_mut);
            if let Some(session) = told.and_then(|told| told.remove("ssh_session")) {
                host["ssh_session"] = session;
            }
            let any = |report: &Value| report.as_object().is_some_and(|r| !r.is_empty());
            let result = report.filter(|r| answered.may_be_structured() && any(r));
            let whole = result.is_some();
            if let Some(result) = result {
                host["result"] = result;
            }
            for (name, text) in [("stdout", ran.stdout), ("stderr", ran.stderr)] {
                if whole && !text.is_empty() {
                    host[name] = serde_json::json!(text);
                } else if !text.is_empty() {
                    host[name] = serde_json::json!(answered.stream(&text));
                }
            }
            if let Some(why) = ran.run.error.filter(|_| !ok) {
                host["error"] = serde_json::json!(answered.error(&why));
            }
            hosts.push(host);
        }
        skipped.extend(
            reach.left_out.iter().map(
                |(node, why)| serde_json::json!({ "node_id": node.to_string(), "reason": why }),
            ),
        );
        let failed = hosts.iter().filter(|h| h["ok"] != true).count();
        let mut answer = serde_json::json!({
            "fleet_command_id": fleet_id,
            "resolved": resolved.iter().map(|n| n.to_string()).collect::<Vec<_>>(),
            "skipped": skipped,
            "hosts": hosts,
            "failed_hosts": failed,
        });
        if let Some(reason) = cancelled {
            answer["cancelled"] = serde_json::json!(reason);
        }
        Ok(ToolInvocationResult::Direct(answer))
    }

    /// `aegis.edge.fleet.cancel` — cancel a running fleet operation.
    ///
    /// Only the tenant that invoked the command, or an operator whose role
    /// may write, may cancel it (ADR-117 §F; ADR-073 §3e, §12). Any other
    /// caller gets `cancelled: false`, the answer for a command that does
    /// not exist.
    async fn invoke_aegis_edge_fleet_cancel_tool(
        &self,
        args: &Value,
        tenant_scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let cancel = self.edge_fleet_cancel.as_ref().ok_or_else(|| {
            SealSessionError::InternalError(
                "edge fleet cancel not configured on this orchestrator".to_string(),
            )
            .answered(crate::domain::seal_session::CallerAnswer::Internal(
                crate::domain::seal_session::InternalFailure::Unavailable,
            ))
        })?;
        let id_str = args
            .get("fleet_command_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::MalformedPayload("missing fleet_command_id".to_string())
            })?;
        let uuid = uuid::Uuid::parse_str(id_str)
            .map_err(|e| SealSessionError::MalformedPayload(format!("fleet_command_id: {e}")))?;
        let cancelled = match crate::application::edge::fleet::FleetCancelAuthority::for_identity(
            &tenant_scope.identity_kind,
            &tenant_scope.authenticated_tenant,
        ) {
            Some(authority) => {
                cancel
                    .cancel(crate::domain::cluster::FleetCommandId(uuid), authority)
                    .await
            }
            None => false,
        };
        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "cancelled": cancelled,
        })))
    }

    /// Look up a tool descriptor in the catalog and check whether it
    /// advertises `executor == "edge"`. Returns false when the catalog is not
    /// configured or the tool is not present.
    ///
    /// ADR-117 §D step 3: when a tool's descriptor declares `executor: "edge"`
    /// and the caller's tenant has exactly one connected edge daemon, the
    /// EdgeRouter dispatches the tool through that edge implicitly (no
    /// explicit `target.*` argument required). This accessor is the data
    /// source for that decision.
    async fn tool_advertises_edge_executor(&self, tool_name: &str) -> bool {
        let Some(catalog) = self.tool_catalog.as_ref() else {
            return false;
        };
        catalog
            .lookup(tool_name)
            .await
            .map(|entry| entry.executor.as_deref() == Some("edge"))
            .unwrap_or(false)
    }
}

/// An edge routing error, answered by its variant (AEGIS ADR-035, Update of
/// 2026-10-04, R5): each names only the caller's own edges, groups and
/// selectors. What the inner loop and the log see is `"<context>: <error>"`,
/// as before.
pub(super) fn edge_refusal(
    context: &str,
    e: crate::domain::edge::EdgeRouterError,
) -> SealSessionError {
    use crate::domain::edge::EdgeRouterError;
    use crate::domain::seal_session::CallerAnswer;
    let answer = match &e {
        EdgeRouterError::NoMatchingEdges | EdgeRouterError::GroupNotFound(_) => {
            CallerAnswer::NotFound(format!("Not found: {e}."))
        }
        EdgeRouterError::CrossTenantAccessDenied { node_id, .. } => {
            CallerAnswer::TenantMismatch(format!("Edge {node_id} is not in your tenant."))
        }
        EdgeRouterError::InsufficientTargets { .. } | EdgeRouterError::SecretsTooLarge(_) => {
            CallerAnswer::InvalidArguments(format!("Invalid tool arguments: {e}"))
        }
        EdgeRouterError::EdgeUnavailable { .. }
        | EdgeRouterError::Timeout(_)
        | EdgeRouterError::EdgeDisconnected => {
            CallerAnswer::EdgeUnavailable(format!("Your edge did not answer: {e}."))
        }
        EdgeRouterError::DaemonTooOld { .. } => {
            CallerAnswer::EdgeUnavailable(format!("Your edge cannot run this: {e}."))
        }
        EdgeRouterError::SecretsNotRecorded(_) => {
            CallerAnswer::EdgeUnavailable(format!("Your edge was not asked: {e}."))
        }
    };
    SealSessionError::InternalError(format!("{context}: {e}")).answered(answer)
}

/// The refusal of a call whose target reaches no host: an edge's own, or,
/// where its one host is away, with what that means for the tool.
fn unreached_refusal(e: crate::application::edge::fleet::resolver::Unreached) -> SealSessionError {
    let Some(why) = e.why else {
        return edge_refusal("resolve", e.error);
    };
    let error = e.error;
    let answer = format!("Your edge did not answer: {error}; {why}.");
    SealSessionError::InternalError(format!("resolve: {error}; {why}")).answered(
        crate::domain::seal_session::CallerAnswer::EdgeUnavailable(answer),
    )
}

/// An image generation call's request, its refusals answered.
struct ImageRequest {
    prompt: String,
    count: u8,
    size: Option<String>,
    alias: String,
    provider: Arc<dyn crate::domain::vision::VisionProvider>,
}

/// The refusal of a workflow step's `path` that leaves the run's volume or
/// names none.
const STEP_PATH_OUTSIDE_THE_RUN: &str = "'path' must name a directory inside the run's volume";

/// The refusal of an image generation step in a run whose record has ended.
const STEP_RUN_HAS_ENDED: &str = "this run has ended";

/// The refusal of an image generation step in a run with no volume, where
/// none can be made.
const STEP_RUN_HAS_NO_VOLUME: &str = "this run has no volume to write into";

/// Where a workflow execution's own volume is registered with the gateway,
/// as an agent state's workspace is.
const RUN_VOLUME_MOUNT: &str = "/workspace";

/// The size of a volume made for a workflow execution's generated images,
/// as a workflow workspace's.
const RUN_VOLUME_SIZE_MB: u64 = 256;

/// A workflow step's `path` as a volume-local directory: `/generated` when
/// absent; refused when it names no directory or climbs out of the volume.
fn step_directory(path: Option<&str>) -> Result<String, &'static str> {
    let path = path.map(str::trim).filter(|p| !p.is_empty());
    let Some(path) = path else {
        return Ok("/generated".to_string());
    };
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() || parts.iter().any(|p| *p == "." || *p == "..") {
        return Err(STEP_PATH_OUTSIDE_THE_RUN);
    }
    Ok(format!("/{}", parts.join("/")))
}

/// A failure of the image generation step in the words of whatever failed,
/// without the tool path's class prefix.
fn step_failure(e: SealSessionError) -> String {
    match e {
        SealSessionError::Answered { shown, .. } => step_failure(*shown),
        SealSessionError::UpstreamUnavailable(words)
        | SealSessionError::InternalError(words)
        | SealSessionError::NotFound(words) => words,
        other => other.to_string(),
    }
}

/// The file extension of a generated image whose bytes are of
/// `content_type`: `jpg` for `image/jpeg`, `png` for `image/png`, `webp` for
/// `image/webp`, and `png` for any other, so a file's name says what its
/// bytes are.
fn generated_image_extension(content_type: &str) -> &'static str {
    match content_type {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        _ => "png",
    }
}

/// The sentence an `aegis.image.generate` answer carries on how its caller
/// fetches each file: `aegis.execution.file` with the file's `volume_id` and
/// `path`, the route an MCP caller outside the chat has to the bytes.
fn generated_fetch_sentence(files: &[Value]) -> String {
    let named: Vec<String> = files
        .iter()
        .map(|file| {
            format!(
                "volume_id {}, path {}",
                file["volume_id"].as_str().unwrap_or_default(),
                file["path"].as_str().unwrap_or_default()
            )
        })
        .collect();
    match named.as_slice() {
        [one] => format!("Fetch it with aegis.execution.file, {one}."),
        many => format!("Fetch each with aegis.execution.file: {}.", many.join("; ")),
    }
}

/// Where `aegis.image.generate` writes its files.
enum GeneratedTarget {
    /// Inside an execution: its workspace volume, and the store its produced
    /// files are recorded in.
    Run {
        executions: Arc<dyn crate::domain::repository::ExecutionRepository>,
        volume: crate::infrastructure::nfs::server::NfsVolumeContext,
    },
    /// Out of band: the person's `chat-attachments` volume.
    Person {
        files: Arc<crate::application::file_operations_service::FileOperationsService>,
        volumes: Arc<crate::application::user_volume_service::UserVolumeService>,
        user_id: String,
        tier: crate::domain::iam::ZaruTier,
    },
}

/// What the workflow interpreter's image generation step asks for (AEGIS
/// ADR-143 I5a), as the state's rendered arguments.
#[derive(Debug, Clone, Default)]
pub struct ImageGenerateStep {
    /// What the image shows.
    pub prompt: String,
    /// The node's image generation alias; absent, the node's first.
    pub alias: Option<String>,
    /// The image size, as `<width>x<height>`.
    pub size: Option<String>,
    /// How many images, 1 to 4; absent, one.
    pub count: Option<u32>,
    /// The directory inside the run's volume the images go under; absent,
    /// `generated/`.
    pub path: Option<String>,
}

/// One image the step wrote: its volume and its path inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedImageFile {
    pub volume_id: crate::domain::shared_kernel::VolumeId,
    pub path: String,
    pub content_type: String,
    pub size_bytes: u64,
}

/// What the step answers: the images written, or, when nothing was
/// generated, the refusal `aegis.image.generate` would answer its caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageGenerateAnswer {
    pub files: Vec<GeneratedImageFile>,
    pub sentence: Option<String>,
}

/// Why the step did not answer.
#[derive(Debug, thiserror::Error)]
pub enum ImageGenerateError {
    /// The workflow execution has no record.
    #[error("{0}")]
    RunNotFound(String),
    /// What the step needs is not configured on this node.
    #[error("{0} is not configured on this node")]
    NotConfigured(&'static str),
    /// The provider, the volume or the record failed.
    #[error("{0}")]
    Failed(String),
}

/// The operator kind a session or run recorded for its caller, if it
/// recorded one (AEGIS security-audits/014 §5, B's caveat). The kind is
/// recorded only from the authenticated identity: at attestation by
/// `/v1/seal/attest`, at start from the starting caller. Any other recorded
/// kind, and none, rebuilds the caller as a consumer, as before (fail
/// closed): only the operator gate needed the real kind, and widening what a
/// service account or a tenant user may do on the SEAL path is not this
/// change's to decide.
fn recorded_operator(
    recorded: Option<&crate::domain::iam::IdentityKind>,
) -> Option<crate::domain::iam::IdentityKind> {
    recorded.filter(|kind| is_operator(kind)).cloned()
}

fn is_operator(kind: &crate::domain::iam::IdentityKind) -> bool {
    matches!(kind, crate::domain::iam::IdentityKind::Operator { .. })
}

/// The one place a session's or a run's caller is rebuilt from what it
/// recorded beside its `sub`: the workload it acts for (AEGIS ADR-164 W6,
/// W9; a session's `workload`, a run's `workload_initiator`), rebuilt that
/// workload in `tenant`; else a recorded workload kind with no initiator (an
/// agent a workload's session started directly), rebuilt that kind; else the
/// operator kind it recorded (AEGIS security-audits/014 §5, B's caveat).
/// `None` for every other caller, which is rebuilt a consumer, as before. A
/// workload is never rebuilt a consumer: it has no person, no tier and no
/// connections.
pub(super) fn recorded_caller(
    sub: &str,
    kind: Option<&crate::domain::iam::IdentityKind>,
    workload: Option<&crate::domain::workload_identity_exchange::WorkloadInitiator>,
    tenant: &TenantId,
) -> Option<crate::domain::iam::UserIdentity> {
    if let Some(workload) = workload {
        return Some(workload.identity(sub, tenant));
    }
    if let Some(kind @ crate::domain::iam::IdentityKind::Workload { .. }) = kind {
        return Some(crate::domain::iam::UserIdentity {
            sub: sub.to_string(),
            realm_slug: crate::domain::workload_identity_exchange::WORKLOAD_REALM.to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: kind.clone(),
        });
    }
    recorded_operator(kind).map(|operator| operator_caller(sub, operator))
}

/// Whether a rebuilt caller takes a person's tier: a consumer does, an
/// operator and a workload never.
fn takes_person_tier(kind: &crate::domain::iam::IdentityKind) -> bool {
    matches!(kind, crate::domain::iam::IdentityKind::ConsumerUser { .. })
}

/// The caller `sub` rebuilt as the operator its session or run recorded.
fn operator_caller(
    sub: &str,
    operator: crate::domain::iam::IdentityKind,
) -> crate::domain::iam::UserIdentity {
    crate::domain::iam::UserIdentity {
        sub: sub.to_string(),
        realm_slug: "aegis-system".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: operator,
    }
}

/// The inner envelope an edge is sent for a tool call: the orchestrator's
/// attestation of its caller (ADR-157 D12), as the host-state tools send it,
/// never an empty token, which an edge refuses.
fn caller_envelope(
    execution_id: crate::domain::execution::ExecutionId,
    caller_identity: Option<&crate::domain::iam::UserIdentity>,
    tenant: &crate::domain::shared_kernel::TenantId,
    context: &str,
) -> crate::infrastructure::aegis_cluster_proto::SealEnvelope {
    let principal = caller_identity
        .map(|identity| identity.sub.clone())
        .unwrap_or_else(|| format!("execution:{execution_id}"));
    crate::application::host_state_service::principal_envelope(
        &crate::application::host_state_service::HostStatePrincipal::Attested {
            principal,
            via: "seal_session",
            reference: execution_id.to_string(),
        },
        tenant,
        context.to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::{generated_fetch_sentence, generated_image_extension};

    /// The image answer names how its caller fetches each file, by the
    /// file's volume and path (row `image-generate-file-unfetchable`).
    #[test]
    fn an_image_answer_names_how_to_fetch_each_file() {
        let file = |n: u8| {
            serde_json::json!({
                "volume_id": "9f0b2e1f-02cb-4e5b-9e45-51b16e5beaf6",
                "path": format!("generated/54a33efd/{n}.jpg"),
                "content_type": "image/jpeg",
                "size_bytes": 242323,
            })
        };
        assert_eq!(
            generated_fetch_sentence(&[file(1)]),
            "Fetch it with aegis.execution.file, volume_id 9f0b2e1f-02cb-4e5b-9e45-51b16e5beaf6, path generated/54a33efd/1.jpg."
        );
        assert_eq!(
            generated_fetch_sentence(&[file(1), file(2)]),
            "Fetch each with aegis.execution.file: volume_id 9f0b2e1f-02cb-4e5b-9e45-51b16e5beaf6, path generated/54a33efd/1.jpg; volume_id 9f0b2e1f-02cb-4e5b-9e45-51b16e5beaf6, path generated/54a33efd/2.jpg."
        );
    }

    #[test]
    fn a_generated_images_extension_follows_its_content_type() {
        for (content_type, extension) in [
            ("image/jpeg", "jpg"),
            ("image/png", "png"),
            ("image/webp", "webp"),
            ("image/gif", "png"),
            ("application/octet-stream", "png"),
            ("", "png"),
        ] {
            assert_eq!(
                generated_image_extension(content_type),
                extension,
                "the extension of '{content_type}'"
            );
        }
    }
}
