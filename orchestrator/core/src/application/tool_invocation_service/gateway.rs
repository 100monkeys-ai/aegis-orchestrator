use super::*;
use crate::application::credential_service::{
    binding_digits, ContextBinding, GroundingRefusal, RemoteServerGrounding, ToolCallActor,
};
use crate::domain::execution::{ContextChoice, ServerChoice};
use crate::domain::seal_session::{CallerAnswer, InternalFailure};
use crate::domain::secrets::{SensitiveString, SensitiveUrl};
use crate::infrastructure::seal_gateway_proto::{
    ActingIdentity, BoundServer, CredentialKind, InvokeToolRequest, ResolvedCredential, ToolSummary,
};
use crate::infrastructure::tool_router::ToolMetadata;
use std::time::Duration;

/// Who a call to the SEAL gateway acts for (AEGIS ADR-132 H4, H6): the
/// person the run acts for (`None` for a run with no recorded person), the
/// calling agent, and the workflow the run belongs to, if any. Taken from
/// the execution's identity, never from a token a caller supplied. With
/// them, the execution's dispatch choices of a binding per remote server
/// (Zaru ADR-0055 D15), read from the execution record; they never reach
/// the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GatewayActing {
    pub(crate) user_id: Option<String>,
    pub(crate) agent_id: AgentId,
    pub(crate) workflow_id: Option<uuid::Uuid>,
    pub(crate) contexts: crate::domain::execution::ExecutionContexts,
    /// Whether the call's execution has a record (an agent's run), as
    /// opposed to a session acting as its person with none (a conversation,
    /// or a remote MCP client; Zaru ADR-0069 D4).
    pub(crate) has_execution_record: bool,
    /// The App's connection that a plan or an apply of a provider state names
    /// itself; none for every other call. No choice of `contexts` stands for
    /// it.
    pub(crate) app: Option<crate::domain::app_connection::AppConnection>,
}

/// Which credential a remote tool call carries (AEGIS ADR-147 Update
/// `execution-token-2026-10-17` X3): the binding the execution's `contexts`
/// chose, or, for a workflow run's own Carbon Forge call, the run's
/// execution token and never the binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CallCredential {
    /// The chosen binding (an agent's call; a run's mint).
    Binding,
    /// The chosen binding, for the one call that gives back a run's token at
    /// its end (X4). It only takes a right away, so it is made whether or
    /// not the run's person still acts in the workspace.
    BindingToRevoke,
    /// The run's execution token, keyed by its execution id.
    ExecutionToken,
}

impl GatewayActing {
    /// The wire's form: an absent person or workflow is the empty string.
    pub(super) fn to_proto(&self) -> ActingIdentity {
        ActingIdentity {
            user_id: self.user_id.clone().unwrap_or_default(),
            agent_id: self.agent_id.to_string(),
            workflow_id: self
                .workflow_id
                .map(|id| id.to_string())
                .unwrap_or_default(),
        }
    }
}

/// The argument by which a call of a remote server's tool says which of
/// several chosen contexts it uses (AEGIS ADR-132 Update (13) S11d, S11e).
/// The name is the platform's, as `_meta` and `_grounding` are; it never
/// leaves the orchestrator.
pub(crate) const CONTEXT_ARGUMENT: &str = "_context";

/// The longest a `_context` value a refusal shows may be (S11e).
const CONTEXT_SHOWN_MAX_CHARS: usize = 64;

/// The refusal `CREDENTIAL_BINDING_REQUIRED` with `message` (AEGIS ADR-132
/// H3, Zaru ADR-0055 D15, ADR-132 Update (13) S11e). `family` is the binding
/// key of a family its person has not connected, and only then given: the
/// refusal then carries that family's `needs` (Zaru ADR-0070 D1 (b)).
pub(super) fn binding_required(message: String, family: Option<&str>) -> SealSessionError {
    let answer = CallerAnswer::CredentialBindingRequired {
        message: message.clone(),
    };
    SealSessionError::NotFound(message).answered(match family {
        Some(key) => answer.needing(crate::application::credential_service::connection_needs(
            key,
        )),
        None => answer,
    })
}

/// The refusal `CREDENTIAL_BINDING_REQUIRED` with `message` and the
/// `needs` that resolves it, for a refusal whose `needs` is not a family
/// its person has not connected: a run that names nothing for the family
/// needs a profile (Zaru ADR-0071 D1 (e)).
pub(super) fn binding_required_needing(
    message: String,
    needs: crate::domain::seal_session::RefusalNeeds,
) -> SealSessionError {
    SealSessionError::NotFound(message.clone())
        .answered(CallerAnswer::CredentialBindingRequired { message }.needing(needs))
}

/// The error of an own server, or of its tool, `name` whose credential could
/// not be made ready. A refusal of what its person stored is theirs to read
/// and to change; any other failure is internal.
pub(super) fn own_server_unresolved(name: &str, error: &anyhow::Error) -> SealSessionError {
    match error.downcast_ref::<crate::domain::own_mcp::OwnMcpRefusal>() {
        Some(refusal) => SealSessionError::NotFound(refusal.sentence())
            .answered(CallerAnswer::Conflict(refusal.sentence())),
        None => SealSessionError::InternalError(format!(
            "resolving the server '{name}' failed: {error}"
        )),
    }
}

/// Connect timeout for SEAL Tooling Gateway gRPC connections.
///
/// Built-in tool dispatch must not hang waiting for the SEAL Tooling Gateway
/// to become reachable. Per ADR-053 / ADR-038 / BC-14, the gateway is a
/// SEPARATE tooling layer — orchestrator built-ins are independent.
const GATEWAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Best-effort timeout for the gateway tool *enumeration* RPC (`list_tools`).
///
/// This call is invoked by the pre-dispatch semantic judge to populate its
/// tool inventory. If the gateway is slow or unresponsive, we proceed with
/// the locally-known built-in tools rather than blocking forever.
const GATEWAY_LIST_TOOLS_TIMEOUT: Duration = Duration::from_secs(5);

/// Timeout for gateway *invocation* RPCs (`invoke_workflow`, `invoke_cli`).
///
/// Unlike enumeration, an invocation timeout MUST surface as an error — the
/// caller invoked a gateway-routed tool and we cannot silently drop the call.
pub(super) const GATEWAY_INVOKE_TIMEOUT: Duration = Duration::from_secs(30);

/// A conversation's listing of its chosen contexts' tools (AEGIS ADR-132
/// S8, ADR-137 R8): the tools, and each chosen own server whose tools could
/// not be listed for this request with the reason (ADR-137 R6). An own
/// server that cannot be listed is answered, never left out silently: a
/// listing that merely lacked its tools reads to the caller as "no such
/// tools", and the companion then tells the person the server is not
/// connected.
#[derive(Debug, Clone, Default)]
pub struct ContextToolListing {
    pub tools: Vec<crate::infrastructure::tool_router::ToolMetadata>,
    pub unlisted: Vec<UnlistedServer>,
    /// Each chosen own server whose tools are answered from its last good
    /// listing because listing it now failed or it asked to wait: told, never
    /// passed off as a fresh listing (own-servers-antifragile (b)).
    pub stale: Vec<StaleListing>,
}

/// A chosen own server answered from its last good listing: the server, the
/// binding, when that listing was made and how old it is, and why it was not
/// listed now (the R6 code and sentence, and the server's wait when it gave
/// one).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StaleListing {
    pub server: String,
    pub binding_id: String,
    pub listed_at: chrono::DateTime<chrono::Utc>,
    pub age_seconds: u64,
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,
}

/// The own servers' part of a listing: their tools, each that could not be
/// listed, and each answered from its last good listing.
#[derive(Debug, Clone, Default)]
pub(super) struct OwnServersListing {
    pub tools: Vec<crate::infrastructure::tool_router::ToolMetadata>,
    pub unlisted: Vec<UnlistedServer>,
    pub stale: Vec<StaleListing>,
}

/// The chosen remote servers' tools, and each chosen binding whose tools
/// could not be listed.
type RemoteListing = (Vec<ToolMetadata>, Vec<UnlistedServer>);

/// One chosen binding whose tools could not be listed, of a person's own
/// server or of one the platform registers: the server's name, the binding
/// chosen, and the refusal's stable code and
/// caller-facing sentence (the gateway's R6 sentence where it gave one,
/// else the fixed sentence of the failure's class).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UnlistedServer {
    pub server: String,
    pub binding_id: String,
    pub code: String,
    pub message: String,
    /// The seconds the server asked the caller to wait before listing it
    /// again, when it said (a rate limit's `Retry-After`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,
}

impl ToolInvocationService {
    /// Put the operator token in `request`'s `authorization` metadata, as
    /// `Bearer <token>`. Without configured credentials the request goes
    /// unauthenticated and the gateway refuses it unless its operator
    /// authentication is off.
    pub(super) async fn authorize_gateway_request<T>(
        &self,
        request: &mut tonic::Request<T>,
    ) -> Result<(), SealSessionError> {
        let Some(source) = &self.seal_gateway_operator_token else {
            return Ok(());
        };
        let authorization = source.authorization().await.map_err(|e| {
            SealSessionError::InternalError(format!("SEAL gateway operator token: {e}"))
        })?;
        let value = authorization
            .expose()
            .parse::<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>()
            .map_err(|_| {
                SealSessionError::InternalError(
                    "SEAL gateway operator token is not a valid metadata value".to_string(),
                )
            })?;
        request.metadata_mut().insert("authorization", value);
        Ok(())
    }

    pub async fn get_available_tools(
        &self,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        let mut tools =
            self.tool_router.list_tools().await.map_err(|e| {
                SealSessionError::InternalError(format!("Failed to list tools: {e}"))
            })?;

        // Best-effort enumeration: gateway failures must NEVER block built-in
        // tool dispatch. Errors and timeouts are swallowed and logged inside
        // `fetch_gateway_tools_grpc`.
        if self.seal_gateway_url.is_some() {
            if let Ok(gateway_tools) = self.fetch_gateway_tools_grpc().await {
                tools.extend(gateway_tools);
            }
        }

        Ok(tools)
    }

    pub async fn get_available_tools_for_agent(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        let agent = self
            .agent_lifecycle
            .get_agent_visible(tenant_id, agent_id)
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!(
                    "Failed to load agent for tool scoping: {e}"
                ))
            })?;

        let declared_tools = self
            .remote_tool_former_names
            .manifest(agent.manifest)
            .spec
            .tools;
        if declared_tools.is_empty() {
            return Ok(Vec::new());
        }

        let tools = self.get_available_tools().await?;
        Ok(tools
            .into_iter()
            .filter(|tool| declared_tools.iter().any(|name| name == &tool.name))
            .collect())
    }

    /// The agent's `spec.execution.llm_timeout_seconds` where its manifest
    /// writes one: the bound on one of its model calls, which the inner loop
    /// enforces; `None` leaves the bound to the agent's model alias (AEGIS
    /// ADR-124, Update of 2026-12-17, clause 4).
    pub(crate) async fn agent_llm_timeout_seconds(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> anyhow::Result<Option<u64>> {
        let agent = self
            .agent_lifecycle
            .get_agent_visible(tenant_id, agent_id)
            .await?;
        Ok(llm_timeout_seconds_of(&agent))
    }

    /// The agent's execution strategy as the supervisor reads it: its
    /// iteration bound and its judges' time, from which a later try's clock
    /// is derived (`supervisor::later_try_clock`).
    pub(crate) async fn agent_execution_strategy(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> anyhow::Result<crate::domain::agent::ExecutionStrategy> {
        let agent = self
            .agent_lifecycle
            .get_agent_visible(tenant_id, agent_id)
            .await?;
        Ok(agent.manifest.spec.execution.clone().unwrap_or_default())
    }

    /// The agent's call budget for one try (`spec.execution.max_tool_calls`,
    /// AEGIS ADR-141, Update of 2026-10-14, R4): 50 when unset.
    pub(crate) async fn agent_max_tool_calls(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> anyhow::Result<u32> {
        let agent = self
            .agent_lifecycle
            .get_agent_visible(tenant_id, agent_id)
            .await?;
        Ok(agent
            .manifest
            .spec
            .execution
            .as_ref()
            .map(|execution| execution.max_tool_calls)
            .unwrap_or_else(crate::domain::agent::default_max_tool_calls))
    }

    /// When the agent's try is done (`spec.execution.done_when`, AEGIS
    /// ADR-141, Update of 2026-10-14, R3): none when unset.
    pub(crate) async fn agent_done_when(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> anyhow::Result<Option<crate::domain::agent::DoneWhen>> {
        let agent = self
            .agent_lifecycle
            .get_agent_visible(tenant_id, agent_id)
            .await?;
        Ok(agent
            .manifest
            .spec
            .execution
            .as_ref()
            .and_then(|execution| execution.done_when.clone()))
    }

    /// The verdict schema a judge declares: the schema of the first
    /// `json_schema` step of `spec.execution.validation`, for an agent
    /// labelled `role: judge`. Any other agent, and a judge declaring no such
    /// step, has none. A judge's model call asks its provider for this
    /// schema as structured output (zaru ITEM-666).
    pub(crate) async fn agent_answer_schema(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> anyhow::Result<Option<serde_json::Value>> {
        let agent = self
            .agent_lifecycle
            .get_agent_visible(tenant_id, agent_id)
            .await?;
        Ok(crate::domain::agent::judge_verdict_schema(&agent.manifest).cloned())
    }

    /// Whether the agent is labelled a judge.
    pub(crate) async fn agent_is_labelled_judge(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
    ) -> anyhow::Result<bool> {
        let agent = self
            .agent_lifecycle
            .get_agent_visible(tenant_id, agent_id)
            .await?;
        Ok(crate::domain::agent::is_labelled_judge(&agent.manifest))
    }

    pub async fn get_available_tools_for_agent_in_context(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
        security_context_name: &str,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        let agent = self
            .agent_lifecycle
            .get_agent_visible(tenant_id, agent_id)
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!(
                    "Failed to load agent for tool scoping: {e}"
                ))
            })?;

        let declared_tools = self
            .remote_tool_former_names
            .manifest(agent.manifest)
            .spec
            .tools;
        if declared_tools.is_empty() {
            return Ok(Vec::new());
        }

        let security_context = self
            .security_context_repo
            .find_by_name(security_context_name)
            .await
            .map_err(SealSessionError::context_unread)?
            .ok_or_else(|| {
                SealSessionError::ConfigurationError(format!(
                    "Security context '{security_context_name}' not found"
                ))
            })?;

        let tools = self.get_available_tools().await?;
        Ok(tools
            .into_iter()
            .filter(|tool| {
                declared_tools.iter().any(|name| name == &tool.name)
                    && security_context.permits_tool_name(&tool.name)
            })
            .collect())
    }

    /// The tools an agent's run sees (AEGIS ADR-132 G5, H4): the built-ins
    /// and the gateway's tools for the tenant, with the `<server>.<tool>`
    /// tools of each remote server the run's person holds a binding to that
    /// is granted to the agent or its workflow, listed by the gateway with
    /// that person's credential; then only the agent's declared tools that
    /// its security context permits. It is served to the agent's own run,
    /// never on the unauthenticated `GET /v1/seal/tools`, which answers the
    /// node-wide list ([`Self::get_available_tools_for_context`]). A gateway
    /// that fails to list leaves the built-ins.
    pub async fn get_available_tools_for_agent_run(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
        execution_id: crate::domain::execution::ExecutionId,
        security_context_name: &str,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        self.agent_run_listing(tenant_id, agent_id, execution_id, security_context_name)
            .await
            .map(|listing| listing.tools)
    }

    /// [`Self::get_available_tools_for_agent_run`], and beside the tools
    /// each server the run chose whose tools could not be listed, and each
    /// own server answered from its last good listing, each with its reason
    /// (AEGIS ADR-137 R6, R8; own-servers-antifragile (d)): the run tells
    /// its model and its log, never only the operator's.
    pub async fn agent_run_listing(
        &self,
        tenant_id: &TenantId,
        agent_id: AgentId,
        execution_id: crate::domain::execution::ExecutionId,
        security_context_name: &str,
    ) -> Result<ContextToolListing, SealSessionError> {
        let agent = self
            .agent_lifecycle
            .get_agent_visible(tenant_id, agent_id)
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!(
                    "Failed to load agent for tool scoping: {e}"
                ))
            })?;
        // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1: the
        // manifest and the run's choices read each server by its own name.
        let manifest = self.remote_tool_former_names.manifest(agent.manifest);
        let declared_tools = manifest.spec.tools.clone();
        // The run's person and its dispatch's choices, as the execution
        // recorded them: never a service account's person (G2,
        // `execution::person_sub`).
        // A record that cannot be read refuses the listing, never listed
        // as a conversation's (aegis-architecture ITEM-316).
        let execution = self.execution_record(execution_id).await?;
        let contexts = execution
            .as_ref()
            .map(|execution| {
                self.remote_tool_former_names
                    .execution_contexts(execution.input.contexts())
            })
            .unwrap_or_default();
        let contexts_of_run = contexts.clone();
        // Zaru ADR-0055 D16: a declared context the dispatch filled with a
        // binding brings its server's tools, unless `spec.tools` names some
        // of them, when the run sees exactly those; an undeclared one brings
        // none.
        let filled_contexts: Vec<String> = manifest
            .spec
            .contexts
            .iter()
            .map(|declared| declared.service.trim().to_string())
            .filter(|service| contexts.is_filled(service))
            .filter(|service| {
                crate::domain::agent::context_brings_whole_server(service, &declared_tools)
            })
            .collect();
        if declared_tools.is_empty() && filled_contexts.is_empty() {
            return Ok(ContextToolListing::default());
        }
        let security_context = self
            .security_context_repo
            .find_by_name(security_context_name)
            .await
            .map_err(SealSessionError::context_unread)?
            .ok_or_else(|| {
                SealSessionError::ConfigurationError(format!(
                    "Security context '{security_context_name}' not found"
                ))
            })?;

        let mut tools =
            self.tool_router.list_tools().await.map_err(|e| {
                SealSessionError::InternalError(format!("Failed to list tools: {e}"))
            })?;
        let mut unlisted = Vec::new();
        if self.seal_gateway_url.is_some() {
            let acting = GatewayActing {
                user_id: execution
                    .as_ref()
                    .and_then(|execution| execution.initiating_user_sub.clone()),
                agent_id,
                workflow_id: self.workflow_of(execution_id, tenant_id).await,
                contexts,
                has_execution_record: execution.is_some(),
                app: None,
            };
            // AEGIS ADR-150 V5: a run's listing reads its bindings' values
            // for the run, and each use is recorded.
            let run = execution.is_some().then_some(execution_id);
            let (bound_servers, bound_unlisted) = self.bound_servers(tenant_id, &acting, run).await;
            unlisted.extend(bound_unlisted);
            let bound_names: Vec<String> = bound_servers
                .iter()
                .map(|bound| bound.server.clone())
                .collect();
            let listing = ListToolsRequest {
                tenant_id: tenant_id.as_str().to_string(),
                acting: Some(acting.to_proto()),
                bound_servers,
                policy: None,
            };
            match self
                .list_gateway_tools(listing, GATEWAY_LIST_TOOLS_TIMEOUT)
                .await
            {
                Ok(listed) => tools.extend(listed.into_iter().map(Self::gateway_tool_metadata)),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "SEAL gateway tool enumeration for an agent's run failed; proceeding with built-in tools only"
                    );
                    // Each server the run chose went unlisted with it.
                    let refusal = listing_refusal(&e).unwrap_or_else(|| ListingRefusal {
                        code: "UPSTREAM_UNAVAILABLE".to_string(),
                        message: crate::domain::seal_session::UPSTREAM_UNAVAILABLE_MESSAGE
                            .to_string(),
                        retry_after_seconds: None,
                    });
                    unlisted.extend(bound_names.into_iter().map(|server| UnlistedServer {
                        server,
                        binding_id: String::new(),
                        code: refusal.code.clone(),
                        message: refusal.message.clone(),
                        retry_after_seconds: refusal.retry_after_seconds,
                    }));
                }
            }
            let (per_binding, per_binding_unlisted) =
                self.listed_per_binding(tenant_id, &acting, run).await;
            tools.extend(per_binding);
            unlisted.extend(per_binding_unlisted);
        }
        let person = execution
            .as_ref()
            .and_then(|execution| execution.initiating_user_sub.as_deref());
        let own_families = self
            .profile_own_families(
                tenant_id,
                person,
                execution
                    .as_ref()
                    .and_then(|execution| execution.input.profile()),
            )
            .await;
        // own-servers-antifragile (d): a server the run could not list is
        // answered to the run with its reason, beside the operator's log.
        let own = self
            .listed_own_mcp_tools(
                tenant_id,
                person,
                &security_context,
                &contexts_as_choices(&contexts_of_run),
                own_families.as_deref(),
            )
            .await;
        tools.extend(own.tools);
        unlisted.extend(own.unlisted);
        let mut tools: Vec<_> = tools
            .into_iter()
            .filter(|tool| {
                let own_family = self.own_server_family(&tool.name);
                let declared = declared_tools.iter().any(|name| name == &tool.name)
                    || self.remote_tool_of(&tool.name).is_some_and(|(server, _)| {
                        filled_contexts.iter().any(|service| service == server)
                    })
                    || own_family.is_some_and(|family| {
                        filled_contexts.iter().any(|service| service == family)
                    });
                declared && self.permits_tool(&security_context, &tool.name)
            })
            .collect();
        // AEGIS ADR-140 D7: a run on a profile is offered only what the
        // profile admits, so the model is not offered what it cannot call.
        if let Some(profile) = execution
            .as_ref()
            .and_then(|execution| execution.input.profile())
        {
            self.narrow_by_profile(tenant_id, person, profile, &contexts_of_run, &mut tools)
                .await;
        }
        self.name_chosen_mailboxes(tenant_id, person, &contexts_of_run, &mut tools)
            .await;
        Ok(ContextToolListing {
            tools,
            unlisted,
            stale: own.stale,
        })
    }

    /// AEGIS ADR-140 D7: keep only the tools `profile` admits, read now as
    /// `person`'s, for a caller acting with the connections of `chosen`; a
    /// profile that cannot be read admits no tool it would govern, so every
    /// tool of `mail`, `calendar` or a remote server is left out.
    pub(super) async fn narrow_by_profile(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        profile: uuid::Uuid,
        chosen: &crate::domain::execution::ExecutionContexts,
        tools: &mut Vec<crate::infrastructure::tool_router::ToolMetadata>,
    ) {
        let admission = match self.run_profiles.as_ref() {
            Some(profiles) => profiles.admission_of(tenant_id, person, profile).await.ok(),
            None => None,
        };
        tools.retain(|tool| match &admission {
            Some(admission) => self.profile_admits_chosen(admission, chosen, &tool.name),
            None => {
                let family = tool.name.split('.').next().unwrap_or(&tool.name);
                !(family == crate::application::profile_service::MAIL_FAMILY
                    || family == crate::application::profile_service::CALENDAR_FAMILY
                    || family == crate::domain::aegis_presets::AEGIS_FAMILY
                    || self.remote_tool_of(&tool.name).is_some()
                    || self.own_server_family(&tool.name).is_some())
            }
        });
    }

    /// AEGIS ADR-125's Update of 2026-10-07 (2) clause 2, ADR-132 Update
    /// (13) S11i: with the run's `imap` set filled, each mail tool's
    /// `mailbox` is an `enum` of the chosen mailboxes' names, described as
    /// "Which of your mailboxes this call uses: " and the names joined by
    /// "; ", so no id reaches a model. ADR-138 K5a gives the calendar tools
    /// the same rule: with the run's `caldav` set filled, `account` is an
    /// `enum` of the chosen accounts' names, described as "Which of your
    /// calendar accounts this call uses: ". With nothing chosen the router's
    /// schema stands.
    async fn name_chosen_mailboxes(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        contexts: &crate::domain::execution::ExecutionContexts,
        tools: &mut [crate::infrastructure::tool_router::ToolMetadata],
    ) {
        self.name_chosen_bindings(
            tenant_id,
            person,
            contexts,
            tools,
            ChosenNames {
                key: crate::application::tools::builtin_mail::MailActing::choice_key(),
                property: "mailbox",
                described: "Which of your mailboxes this call uses: ",
                of_tool: crate::application::tools::builtin_mail::is_mail_tool,
            },
        )
        .await;
        self.name_chosen_bindings(
            tenant_id,
            person,
            contexts,
            tools,
            ChosenNames {
                key: crate::application::tools::builtin_calendar::CalendarActing::choice_key(),
                property: "account",
                described: "Which of your calendar accounts this call uses: ",
                of_tool: crate::application::tools::builtin_calendar::is_calendar_tool,
            },
        )
        .await;
    }

    /// With the run's set for `names.key` filled, each tool `names.of_tool`
    /// holds has its `names.property` rewritten to an `enum` of the chosen
    /// bindings' context names, described as `names.described` and the
    /// names joined by "; ".
    async fn name_chosen_bindings(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        contexts: &crate::domain::execution::ExecutionContexts,
        tools: &mut [crate::infrastructure::tool_router::ToolMetadata],
        names: ChosenNames,
    ) {
        let ServerChoice::Bindings(chosen) = contexts.server(names.key) else {
            return;
        };
        let (Some(person), Some(source)) = (person, &self.tool_credentials) else {
            return;
        };
        let named = match source.context_bindings(tenant_id, person, names.key).await {
            Ok(named) => named,
            Err(e) => {
                tracing::warn!(error = %e, key = names.key, "the run's chosen bindings could not be named; their tools keep their schema");
                return;
            }
        };
        let chosen_names: Vec<String> = chosen
            .iter()
            .filter_map(|id| named.iter().find(|b| &b.id == id))
            .map(|b| b.name.clone())
            .collect();
        if chosen_names.is_empty() {
            return;
        }
        let property = serde_json::json!({
            "type": "string",
            "enum": chosen_names,
            "description": format!("{}{}", names.described, chosen_names.join("; ")),
        });
        for tool in tools.iter_mut().filter(|tool| (names.of_tool)(&tool.name)) {
            if let Some(properties) = tool
                .input_schema
                .get_mut("properties")
                .and_then(serde_json::Value::as_object_mut)
            {
                properties.insert(names.property.to_string(), property.clone());
            }
        }
    }

    /// The tools of each remote server whose chosen set holds two or more
    /// bindings (AEGIS ADR-132 Update (13) S11d, S11k): one gateway
    /// `ListTools` per binding, each carrying exactly that binding's
    /// credential (the gateway lists every bound server under
    /// `<server>.<tool>`, so two credentials in one request would list the
    /// same names with nothing saying which answered). Each tool is listed
    /// once, with a required `_context` naming the bindings whose own
    /// listing carried it, in the set's order. A binding that is not the
    /// person's own active one for the server is not listed.
    async fn listed_per_binding(
        &self,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        run: Option<crate::domain::execution::ExecutionId>,
    ) -> RemoteListing {
        let (Some(user_id), Some(source)) = (acting.user_id.as_deref(), &self.tool_credentials)
        else {
            return (Vec::new(), Vec::new());
        };
        if !self.gateway_channel_is_confidential() {
            return (Vec::new(), Vec::new());
        }
        let mut tools = Vec::new();
        let mut unlisted = Vec::new();
        for server in &self.remote_tool_servers {
            let ServerChoice::Bindings(chosen) = acting.contexts.server(server) else {
                continue;
            };
            if chosen.len() < 2 {
                continue;
            }
            let named = match source.context_bindings(tenant_id, user_id, server).await {
                Ok(named) => named,
                Err(e) => {
                    tracing::warn!(server = %server, error = %e, "the chosen contexts of a remote server could not be named; its tools are not listed");
                    let error = credential_unreadable(server);
                    unlisted.extend(chosen.iter().map(|id| unlisted_server(server, id, &error)));
                    continue;
                }
            };
            let mut by_tool: Vec<(ToolSummary, Vec<ContextBinding>)> = Vec::new();
            for id in &chosen {
                let Some(binding) = named.iter().find(|b| &b.id == id) else {
                    tracing::warn!(server = %server, binding = %binding_digits(id), "a chosen binding is not an active credential of the person's for the server; its tools are not listed");
                    unlisted.push(not_usable_here(server, id, tenant_id));
                    continue;
                };
                let bound = match self
                    .bound_server(
                        tenant_id,
                        user_id,
                        acting,
                        server,
                        ContextChoice::Binding(*id),
                        run,
                    )
                    .await
                {
                    Ok(Some(bound)) => bound,
                    Ok(None) => continue,
                    Err(e) => {
                        unlisted.push(unlisted_server(server, id, &e));
                        continue;
                    }
                };
                let listing = ListToolsRequest {
                    tenant_id: tenant_id.as_str().to_string(),
                    acting: Some(acting.to_proto()),
                    bound_servers: vec![bound],
                    policy: None,
                };
                let listed = match self
                    .list_gateway_tools(listing, GATEWAY_LIST_TOOLS_TIMEOUT)
                    .await
                {
                    Ok(listed) => listed,
                    Err(e) => {
                        tracing::warn!(server = %server, error = %e, "SEAL gateway tool enumeration for one chosen context failed; its tools are not listed");
                        unlisted.push(unlisted_server(server, id, &e));
                        continue;
                    }
                };
                for item in listed {
                    if self
                        .remote_tool_of(&item.name)
                        .is_none_or(|(of, _)| of != server)
                    {
                        continue;
                    }
                    match by_tool.iter_mut().find(|(seen, _)| seen.name == item.name) {
                        Some((_, bindings)) => bindings.push(binding.clone()),
                        None => by_tool.push((item, vec![binding.clone()])),
                    }
                }
            }
            for (summary, bindings) in by_tool {
                if let Some(tool) = Self::with_context_property(
                    Self::gateway_tool_metadata(summary),
                    server,
                    &bindings,
                ) {
                    tools.push(tool);
                }
            }
        }
        (tools, unlisted)
    }

    /// `tool` with S11d's required `_context`: a string whose `enum` is the
    /// names of `bindings`, described as
    /// `"Which of your <server> contexts this call uses: "` and each name
    /// with what it reaches, joined by `"; "`.
    /// `None`, and the operator's log says so, when the tool's own schema
    /// already declares `_context`.
    fn with_context_property(
        mut tool: crate::infrastructure::tool_router::ToolMetadata,
        server: &str,
        bindings: &[ContextBinding],
    ) -> Option<crate::infrastructure::tool_router::ToolMetadata> {
        if !tool.input_schema.is_object() {
            tool.input_schema = serde_json::json!({ "type": "object" });
        }
        let schema = tool.input_schema.as_object_mut()?;
        let properties = schema
            .entry("properties")
            .or_insert_with(|| serde_json::json!({}));
        if !properties.is_object() {
            *properties = serde_json::json!({});
        }
        let properties = properties.as_object_mut()?;
        if properties.contains_key(CONTEXT_ARGUMENT) {
            tracing::warn!(
                tool = %tool.name,
                "a remote tool declares the platform's '_context' argument itself; it is not listed while several contexts of its server are chosen"
            );
            return None;
        }
        let described: Vec<String> = bindings
            .iter()
            .map(|b| format!("{} ({})", b.name, b.reach_text()))
            .collect();
        properties.insert(
            CONTEXT_ARGUMENT.to_string(),
            serde_json::json!({
                "type": "string",
                "enum": bindings.iter().map(|b| b.name.clone()).collect::<Vec<_>>(),
                "description": format!(
                    "Which of your {server} contexts this call uses: {}",
                    described.join("; ")
                ),
            }),
        );
        let required = schema
            .entry("required")
            .or_insert_with(|| serde_json::json!([]));
        if !required.is_array() {
            *required = serde_json::json!([]);
        }
        if let Some(required) = required.as_array_mut() {
            required.push(serde_json::Value::String(CONTEXT_ARGUMENT.to_string()));
        }
        Some(tool)
    }

    /// Each remote server the acting person holds a binding to granted to
    /// the acting agent or its workflow, with that person's credential, for
    /// the gateway to list its tools (AEGIS ADR-132 H4); for a server the
    /// execution's dispatch chose one binding or none for, that choice
    /// instead (Zaru ADR-0055 D15). A server whose chosen set holds two or
    /// more bindings is not here: each of its bindings is listed by its own
    /// request (ADR-132 Update (13) S11d, S11k,
    /// [`Self::listed_per_binding`]). None for a run with no person, and
    /// none over a plaintext channel (H8): a credential is never sent there,
    /// and the reason is logged. Beside them, each chosen binding whose
    /// credential could not be read, with the reason (AEGIS ADR-137 R6 as
    /// the context listing tells it for every chosen server).
    async fn bound_servers(
        &self,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        run: Option<crate::domain::execution::ExecutionId>,
    ) -> (Vec<BoundServer>, Vec<UnlistedServer>) {
        let (Some(user_id), Some(_)) = (acting.user_id.as_deref(), &self.tool_credentials) else {
            return (Vec::new(), Vec::new());
        };
        if self.remote_tool_servers.is_empty() {
            return (Vec::new(), Vec::new());
        }
        if !self.gateway_channel_is_confidential() {
            tracing::error!(
                "an agent's tool list would carry the acting user's credentials to the SEAL \
                 gateway over a plaintext channel; none was sent and no remote server's tools \
                 are listed. Configure seal_gateway.url as an https address"
            );
            return (Vec::new(), Vec::new());
        }
        let mut bound = Vec::new();
        let mut unlisted = Vec::new();
        for server in &self.remote_tool_servers {
            let Some(context) = acting.contexts.server(server).single() else {
                continue;
            };
            match self
                .bound_server(tenant_id, user_id, acting, server, context, run)
                .await
            {
                Ok(Some(server)) => bound.push(server),
                Ok(None) => {
                    if let ContextChoice::Binding(id) = context {
                        unlisted.push(not_usable_here(server, &id, tenant_id));
                    }
                }
                Err(e) => {
                    if let ContextChoice::Binding(id) = context {
                        unlisted.push(unlisted_server(server, &id, &e));
                    }
                }
            }
        }
        (bound, unlisted)
    }

    /// `server` bound with the acting person's credential as `context`
    /// selects it, `None` when it resolves none, or the failure to read it
    /// (logged here) as the caller is told it. Inside the run `run`, the
    /// value is read for the run and its use recorded (AEGIS ADR-150 V5).
    async fn bound_server(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        acting: &GatewayActing,
        server: &str,
        context: ContextChoice,
        run: Option<crate::domain::execution::ExecutionId>,
    ) -> Result<Option<crate::infrastructure::seal_gateway_proto::BoundServer>, SealSessionError>
    {
        let Some(source) = self.tool_credentials.as_ref() else {
            return Ok(None);
        };
        let actor = ToolCallActor {
            tenant_id,
            user_id,
            agent_id: acting.agent_id,
            workflow_id: acting.workflow_id,
            context,
        };
        let resolved = match run {
            Some(execution_id) => {
                source
                    .run_tool_server_credential(&actor, server, execution_id.0)
                    .await
            }
            None => source.tool_server_credential(&actor, server).await,
        };
        match resolved {
            Ok(Some(credential)) => Ok(Some(
                crate::infrastructure::seal_gateway_proto::BoundServer {
                    server: server.to_string(),
                    credential: Some(ResolvedCredential {
                        kind: CredentialKind::BearerToken as i32,
                        value: credential.expose().to_string(),
                    }),
                    // aegis-proto #34 added these. Empty is the pre-hand-off call:
                    // the gateway already knows the server, and no header template ran.
                    server_url: String::new(),
                    credential_headers: Vec::new(),
                },
            )),
            Ok(None) => Ok(None),
            Err(e) => {
                tracing::warn!(
                    server = %server,
                    error = %e,
                    "the acting user's credential for a remote tool server could not be resolved; its tools are not listed"
                );
                Err(credential_unreadable(server))
            }
        }
    }

    pub async fn get_available_tools_for_context(
        &self,
        security_context_name: &str,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        let security_context = self
            .security_context_repo
            .find_by_name(security_context_name)
            .await
            .map_err(SealSessionError::context_unread)?
            .ok_or_else(|| {
                SealSessionError::ConfigurationError(format!(
                    "Security context '{security_context_name}' not found"
                ))
            })?;

        tracing::debug!(
            context = %security_context.name,
            capabilities_count = security_context.capabilities.len(),
            capabilities = ?security_context.capabilities.iter().map(|c| &c.tool_pattern).collect::<Vec<_>>(),
            "Filtering tools for security context"
        );

        let tools = self.get_available_tools().await?;
        let total_before = tools.len();
        let filtered: Vec<_> = tools
            .into_iter()
            .filter(|tool| {
                let permitted = security_context.permits_tool_name(&tool.name);
                tracing::debug!(tool = %tool.name, permitted, "Tool filter check");
                permitted
            })
            .collect();

        tracing::debug!(
            context = %security_context.name,
            total_before,
            total_after = filtered.len(),
            tools = ?filtered.iter().map(|t| &t.name).collect::<Vec<_>>(),
            "Filtered tools result"
        );

        Ok(filtered)
    }

    /// The person's own active bindings of the family `key` chooses and
    /// connects under (Zaru ADR-0069 D1; `connection_key`): mailboxes for
    /// `imap`, calendar accounts for `caldav`, a remote server's bindings
    /// for its name. `None` when the node serves no such family (no mail
    /// tools, no calendar tools, or no credential source), so nothing is
    /// told about a family the node cannot reach.
    pub(super) async fn person_bindings(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        key: &str,
    ) -> Result<Option<Vec<ContextBinding>>, SealSessionError> {
        match key {
            crate::domain::credential::CredentialProvider::IMAP => match self.mail_tools.as_deref()
            {
                Some(tools) => tools.person_mailboxes(tenant_id, user_id).await.map(Some),
                None => Ok(None),
            },
            crate::application::credential_service::CALENDAR_CHOICE_KEY => {
                match self.calendar_tools.as_deref() {
                    Some(tools) => tools.person_accounts(tenant_id, user_id).await.map(Some),
                    None => Ok(None),
                }
            }
            server => match self.tool_credentials.as_ref() {
                Some(source) => source
                    .context_bindings(tenant_id, user_id, server)
                    .await
                    .map(Some)
                    .map_err(|e| {
                        SealSessionError::InternalError(format!(
                            "binding lookup for '{server}' failed: {e}"
                        ))
                        .answered(CallerAnswer::Internal(InternalFailure::Server))
                    }),
                None => Ok(None),
            },
        }
    }

    /// The person's plan context (Zaru ADR-0069 D1): `zaru-<tier>` for the
    /// tier the session was attested with, else `zaru-free`, the lowest
    /// plan, so an escalated session, whose tier the attestation does not
    /// record, never reaches beyond what every plan admits.
    pub(super) fn person_plan_context(tier: Option<&str>) -> String {
        tier.and_then(crate::domain::iam::ZaruTier::from_claim)
            .unwrap_or(crate::domain::iam::ZaruTier::Free)
            .to_security_context_name()
            .to_string()
    }

    /// The tools a session acting as its person may call, as the Zaru MCP
    /// server lists them (Zaru ADR-0069 D1, D7, Zaru ADR-0071 D3): see
    /// [`Self::get_available_tools_for_person`], for the credential that
    /// attested the session. A session with no person answers its context's
    /// tools.
    pub async fn get_available_tools_for_session(
        &self,
        session: &crate::domain::seal_session::SealSession,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        match session.user_id.as_deref() {
            Some(user_id) => {
                self.get_available_tools_for_person(
                    &session.security_context.name,
                    &session.tenant_id,
                    user_id,
                    session.zaru_tier.as_deref(),
                    session.operator_escalation.is_some(),
                    session.attested_by,
                    None,
                )
                .await
            }
            None => {
                self.get_available_tools_for_context(&session.security_context.name)
                    .await
            }
        }
    }

    /// The tools the person `user_id` in `tenant_id` may call, attested
    /// under `security_context_name` with the plan `tier`, `escalated` when
    /// the key holds an operator escalation, by `credential`: what
    /// `GET /v1/seal/tools` answers a caller that presents its credential.
    ///
    /// The context's tools (with the person's plan context's added under an
    /// operator escalation), and of the connection families: for the person's
    /// own session token, every family they hold an active binding of, with
    /// the tools of each remote server they hold one of (Zaru ADR-0069 D1,
    /// D7); for an API key, only the families its profile names, listed with
    /// that profile's bindings and narrowed by its tools, and with no profile
    /// none (Zaru ADR-0071 D1, D3, D4).
    #[allow(clippy::too_many_arguments)]
    pub async fn get_available_tools_for_person(
        &self,
        security_context_name: &str,
        tenant_id: &TenantId,
        user_id: &str,
        tier: Option<&str>,
        escalated: bool,
        credential: crate::domain::seal_session::AttestingCredential,
        // The profile a key's listing names beside the key's own (its
        // `X-Zaru-Profile`), which narrows it as a call's `_meta.profile`
        // does (AEGIS ADR-140 Updates, 2026-12-13, D-b revised item 4 (d)).
        narrowed_by: Option<uuid::Uuid>,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        let mut tools = self
            .get_available_tools_for_context(security_context_name)
            .await?;
        let plan_name = Self::person_plan_context(tier);
        if escalated && plan_name != security_context_name {
            for tool in self.get_available_tools_for_context(&plan_name).await? {
                if !tools.iter().any(|listed| listed.name == tool.name) {
                    tools.push(tool);
                }
            }
        }
        if let crate::domain::seal_session::AttestingCredential::ApiKey { profile } = credential {
            return self
                .tools_for_key(
                    security_context_name,
                    &plan_name,
                    escalated,
                    tenant_id,
                    user_id,
                    crate::domain::execution::ProfileChain::of(profile, [])
                        .narrowed_by(narrowed_by),
                    tools,
                )
                .await;
        }
        let mut connected: std::collections::HashMap<String, Option<Vec<ContextBinding>>> =
            std::collections::HashMap::new();
        for server in self.remote_tool_servers.clone() {
            let bindings = self.person_bindings(tenant_id, user_id, &server).await?;
            connected.insert(server, bindings);
        }
        let mut kept = Vec::with_capacity(tools.len());
        for tool in tools {
            let key = crate::application::credential_service::connection_key(
                &tool.name,
                &self.remote_tool_servers,
            )
            .map(str::to_string);
            let Some(key) = key else {
                kept.push(tool);
                continue;
            };
            if !connected.contains_key(&key) {
                let bindings = self.person_bindings(tenant_id, user_id, &key).await?;
                connected.insert(key.clone(), bindings);
            }
            if connected[&key]
                .as_ref()
                .is_none_or(|bindings| !bindings.is_empty())
            {
                kept.push(tool);
            }
        }
        // Each remote server the person holds a binding of is listed with
        // their newest one, as a call with no choice resolves (D4).
        let mut choices = serde_json::Map::new();
        for server in &self.remote_tool_servers {
            if let Some(Some(newest)) = connected
                .get(server)
                .map(|b| b.as_ref().and_then(|b| b.last()))
            {
                choices.insert(server.clone(), Value::String(newest.id.0.to_string()));
            }
        }
        if !choices.is_empty() {
            let mut contexts = vec![self
                .security_context_repo
                .find_by_name(security_context_name)
                .await
                .map_err(SealSessionError::context_unread)?];
            if escalated && plan_name != security_context_name {
                contexts.push(
                    self.security_context_repo
                        .find_by_name(&plan_name)
                        .await
                        .map_err(SealSessionError::context_unread)?,
                );
            }
            for context in contexts.into_iter().flatten() {
                for tool in self
                    .listed_remote_tools(
                        tenant_id,
                        Some(user_id.to_string()),
                        AgentId::new(),
                        &context,
                        &choices,
                    )
                    .await?
                {
                    if !kept.iter().any(|listed| listed.name == tool.name) {
                        kept.push(tool);
                    }
                }
            }
        }
        Ok(kept)
    }

    /// The listing of an API key (Zaru ADR-0071 D1, D3): `tools` less every
    /// connection family its profiles do not all name (all of them with no
    /// profile, or with one that can no longer be read), with the tools of
    /// each remote server they name listed with the bindings every one
    /// holds, narrowed by each profile's tools (AEGIS ADR-140 Updates,
    /// 2026-12-13, D-b revised item 4 (d)).
    #[allow(clippy::too_many_arguments)]
    async fn tools_for_key(
        &self,
        security_context_name: &str,
        plan_name: &str,
        escalated: bool,
        tenant_id: &TenantId,
        user_id: &str,
        chain: crate::domain::execution::ProfileChain,
        tools: Vec<crate::infrastructure::tool_router::ToolMetadata>,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        let read = self.chain_contexts(tenant_id, Some(user_id), &chain).await;
        let profiles_read = read.is_ok();
        let named = read.unwrap_or_default();
        let names = |key: &str| {
            matches!(
                named.server(key),
                crate::domain::execution::ServerChoice::Bindings(_)
            )
        };
        let mut kept: Vec<_> = tools
            .into_iter()
            .filter(|tool| {
                crate::application::credential_service::connection_key(
                    &tool.name,
                    &self.remote_tool_servers,
                )
                .is_none_or(names)
            })
            .collect();
        let mut choices = serde_json::Map::new();
        for (server, choice) in named.servers() {
            if let crate::domain::execution::ServerChoice::Bindings(ids) = choice {
                if self.remote_tool_servers.iter().any(|name| name == server) {
                    choices.insert(
                        server.to_string(),
                        Value::Array(
                            ids.iter()
                                .map(|id| Value::String(id.0.to_string()))
                                .collect(),
                        ),
                    );
                }
            }
        }
        if !choices.is_empty() {
            let mut names = vec![security_context_name.to_string()];
            if escalated && plan_name != security_context_name {
                names.push(plan_name.to_string());
            }
            for name in names {
                let Some(context) = self
                    .security_context_repo
                    .find_by_name(&name)
                    .await
                    .map_err(SealSessionError::context_unread)?
                else {
                    continue;
                };
                for tool in self
                    .listed_remote_tools(
                        tenant_id,
                        Some(user_id.to_string()),
                        AgentId::new(),
                        &context,
                        &choices,
                    )
                    .await?
                {
                    if !kept.iter().any(|listed| listed.name == tool.name) {
                        kept.push(tool);
                    }
                }
            }
        }
        // An active operator escalation adds the operator-only tools beside
        // the key's profiles, as a call admits them: only when every profile
        // can be read (AEGIS ADR-140, Update of 2026-12-24).
        let mut added: Vec<_> = if escalated && profiles_read {
            kept.iter()
                .filter(|tool| crate::domain::aegis_presets::added_by_escalation(&tool.name))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        for profile in chain.all() {
            self.narrow_by_profile(tenant_id, Some(user_id), profile, &named, &mut kept)
                .await;
        }
        added.retain(|tool| !kept.iter().any(|listed| listed.name == tool.name));
        kept.extend(added);
        Ok(kept)
    }

    /// The SEAL gateway's node-wide tool list, best effort: a slow, failing or
    /// unreachable gateway answers an empty list, so built-in dispatch and
    /// the semantic judge's inventory never wait on it. The request names no
    /// user and carries no credential: a tool a user's own binding opens is
    /// never in this list (AEGIS ADR-132's Update (3), H7's row on the
    /// unauthenticated `GET /v1/seal/tools`).
    pub(super) async fn fetch_gateway_tools_grpc(
        &self,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        if self.seal_gateway_url.is_none() {
            return Err(SealSessionError::ConfigurationError(
                "seal_gateway.url is not configured".to_string(),
            ));
        }
        let listed = match self
            .list_gateway_tools(ListToolsRequest::default(), GATEWAY_LIST_TOOLS_TIMEOUT)
            .await
        {
            Ok(listed) => {
                if let Ok(mut families) = self.node_wide_families.lock() {
                    for item in &listed {
                        if let Some(family) = item.name.split('.').next() {
                            if !family.is_empty() {
                                families.insert(family.to_string());
                            }
                        }
                    }
                }
                listed
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "SEAL gateway tool enumeration failed; proceeding with built-in tools only"
                );
                return Ok(Vec::new());
            }
        };
        Ok(listed
            .into_iter()
            .map(Self::gateway_tool_metadata)
            .collect())
    }

    /// A tool the gateway listed, as the orchestrator advertises it.
    pub(super) fn gateway_tool_metadata(
        item: ToolSummary,
    ) -> crate::infrastructure::tool_router::ToolMetadata {
        let input_schema = if !item.input_schema_json.is_empty() {
            serde_json::from_str(&item.input_schema_json)
                .unwrap_or_else(|_| Self::dummy_input_schema(&item.kind))
        } else {
            Self::dummy_input_schema(&item.kind)
        };
        crate::infrastructure::tool_router::ToolMetadata {
            name: item.name,
            description: item.description,
            input_schema,
            ..Default::default()
        }
    }

    /// The gateway's `ListTools` answer to `listing`, bounded by `timeout`.
    /// Every failure is an error here; the best-effort callers downgrade it.
    pub(super) async fn list_gateway_tools(
        &self,
        listing: ListToolsRequest,
        timeout: Duration,
    ) -> Result<Vec<ToolSummary>, SealSessionError> {
        let mut client = self.connect_gateway().await?;
        let mut request = tonic::Request::new(listing);
        self.authorize_gateway_request(&mut request).await?;
        match tokio::time::timeout(timeout, client.list_tools(request)).await {
            Ok(Ok(response)) => Ok(response.into_inner().tools),
            Ok(Err(status)) => Err(gateway_refusal("list_tools", "", &status)),
            Err(_) => Err(SealSessionError::InternalError(format!(
                "seal tooling gateway list_tools timeout after {}s",
                timeout.as_secs()
            ))),
        }
    }

    /// A channel to the configured gateway, its connect bounded: an
    /// unreachable gateway fails fast with an internal error that names the
    /// gateway by its redacted address.
    pub(super) async fn connect_gateway(
        &self,
    ) -> Result<GatewayInvocationServiceClient<tonic::transport::Channel>, SealSessionError> {
        let gateway_url = self.seal_gateway_url.as_deref().ok_or_else(|| {
            SealSessionError::ConfigurationError("seal_gateway.url is not configured".to_string())
        })?;
        let endpoint = self.gateway_endpoint(gateway_url)?;
        match tokio::time::timeout(GATEWAY_CONNECT_TIMEOUT, endpoint.connect()).await {
            Ok(Ok(channel)) => Ok(GatewayInvocationServiceClient::new(channel)),
            Ok(Err(e)) => Err(SealSessionError::InternalError(format!(
                "seal tooling gateway connect failed ({}): {e}",
                SensitiveUrl::new(gateway_url)
            ))),
            Err(_) => Err(SealSessionError::InternalError(format!(
                "seal tooling gateway connect timeout after {}s ({})",
                GATEWAY_CONNECT_TIMEOUT.as_secs(),
                SensitiveUrl::new(gateway_url)
            ))),
        }
    }

    /// The endpoint of `gateway_url`. An `https` gateway is dialled over TLS
    /// and its certificate verified against the configured CA, or the
    /// system's roots when none is configured (AEGIS ADR-132 H8); the name
    /// verified is the URL's host.
    fn gateway_endpoint(
        &self,
        gateway_url: &str,
    ) -> Result<tonic::transport::Endpoint, SealSessionError> {
        let endpoint = tonic::transport::Endpoint::from_shared(gateway_url.to_string())
            .map_err(|e| {
                SealSessionError::InternalError(format!(
                    "seal tooling gateway invalid URL '{}': {e}",
                    SensitiveUrl::new(gateway_url)
                ))
            })?
            .connect_timeout(GATEWAY_CONNECT_TIMEOUT);
        if !gateway_url_is_tls(gateway_url) {
            return Ok(endpoint);
        }
        let tls = match &self.seal_gateway_ca {
            Some(ca) => tonic::transport::ClientTlsConfig::new().ca_certificate(ca.clone()),
            None => tonic::transport::ClientTlsConfig::new().with_native_roots(),
        };
        endpoint.tls_config(tls).map_err(|e| {
            SealSessionError::InternalError(format!(
                "seal tooling gateway TLS configuration for '{}' failed: {e}",
                SensitiveUrl::new(gateway_url)
            ))
        })
    }

    fn dummy_input_schema(kind: &str) -> serde_json::Value {
        if kind == "cli" {
            serde_json::json!({
                "type":"object",
                "properties": {
                    "subcommand": {"type":"string"},
                    "args": {"type":"array","items":{"type":"string"}}
                },
                "required": ["subcommand"]
            })
        } else {
            serde_json::json!({"type":"object"})
        }
    }

    /// Who a call of `agent_id` in `execution_id` acts for (AEGIS ADR-132
    /// H4, H6): the caller when the caller is a person, never a service
    /// account; the workflow the execution's workflow run belongs to, read in
    /// the same tenant. A workflow that cannot be read is named as none. The
    /// dispatch's choices are the execution record's (Zaru ADR-0055 D15,
    /// D17), and a call's own choices are then not read. When the execution
    /// has no record (a session attested for a conversation, with no
    /// execution), the choices are the call's (`call_contexts`, the payload's
    /// `_meta.contexts`, AEGIS ADR-132 S7), and none when it carries none.
    pub(super) async fn gateway_acting(
        &self,
        agent_id: AgentId,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_id: &TenantId,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        call_contexts: Option<&crate::domain::execution::ExecutionContexts>,
    ) -> GatewayActing {
        let (contexts, has_execution_record) = match self
            .execution_service
            .find_execution_unscoped(execution_id)
            .await
        {
            // A call made on its person's answer carries of them what the
            // run's profiles still hold (AEGIS ADR-140 D7).
            Ok(Some(execution)) => (
                super::facade::as_held_at_answer(
                    execution_id,
                    self.remote_tool_former_names
                        .execution_contexts(execution.input.contexts()),
                ),
                true,
            ),
            Ok(None) => (call_contexts.cloned().unwrap_or_default(), false),
            // A record that cannot be read is held a run's that chose
            // nothing, so it reaches none of its person's bindings
            // (aegis-architecture ITEM-316).
            Err(_) => (Default::default(), true),
        };
        GatewayActing {
            user_id: crate::application::execution::person_sub(caller_identity),
            agent_id,
            workflow_id: self.workflow_of(execution_id, tenant_id).await,
            contexts,
            has_execution_record,
            app: None,
        }
    }

    /// Who a workflow run's own step acts for when it calls a remote
    /// server (AEGIS ADR-147 C4, C5): the run's person, no agent, the
    /// workflow the run is of, and the run's own choices of a binding per
    /// server, read from its record (Zaru ADR-0055 D15); the run has a
    /// record, so a server it chose nothing for reaches none of its
    /// person's bindings.
    pub(super) fn run_acting(
        person: Option<&str>,
        workflow_id: Option<uuid::Uuid>,
        contexts: crate::domain::execution::ExecutionContexts,
    ) -> GatewayActing {
        GatewayActing {
            user_id: person.filter(|p| !p.is_empty()).map(str::to_string),
            agent_id: AgentId(uuid::Uuid::nil()),
            workflow_id,
            contexts,
            has_execution_record: true,
            app: None,
        }
    }

    /// A workflow run's own call of `tool` on the remote server `server`
    /// (AEGIS ADR-147 C4, C5): through the gateway's `InvokeTool`, as an
    /// agent's call of a remote tool goes (AEGIS ADR-132 H1 to H8), never by
    /// any other path. A Carbon Forge call carries the run's execution
    /// token, never the binding, and is refused when the run holds none
    /// (ADR-147 Update `execution-token-2026-10-17` X3).
    pub(super) async fn invoke_remote_tool_for_run(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        server: &str,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, SealSessionError> {
        self.invoke_remote_tool(
            crate::domain::execution::ExecutionId(run),
            tenant_id,
            acting,
            server,
            tool,
            args,
            None,
            CallCredential::ExecutionToken,
        )
        .await
    }

    /// A workflow run's call of `tool` with the credential of the binding
    /// its `contexts` chose: for the run's execution token, only to ground
    /// and mint it (ADR-147 Update `execution-token-2026-10-17` X2);
    /// [`Self::revoke_execution_token_for_run`] gives it back.
    pub(super) async fn invoke_remote_tool_with_binding_for_run(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        server: &str,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, SealSessionError> {
        self.invoke_remote_tool(
            crate::domain::execution::ExecutionId(run),
            tenant_id,
            acting,
            server,
            tool,
            args,
            None,
            CallCredential::Binding,
        )
        .await
    }

    /// Give back the execution token `token_id` of the run `run` on `server`
    /// with the credential of the binding its `contexts` chose (ADR-147
    /// Update `execution-token-2026-10-17` X4). The tool is fixed here: no
    /// other call is made with [`CallCredential::BindingToRevoke`].
    pub(super) async fn revoke_execution_token_for_run(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        server: &str,
        token_id: &str,
    ) -> Result<serde_json::Value, SealSessionError> {
        self.invoke_remote_tool(
            crate::domain::execution::ExecutionId(run),
            tenant_id,
            acting,
            server,
            crate::domain::execution_token::REVOKE_EXECUTION_TOOL,
            serde_json::json!({ "token_id": token_id }),
            None,
            CallCredential::BindingToRevoke,
        )
        .await
    }

    /// The tools of each remote server a conversation chose a binding for
    /// (AEGIS ADR-132 S8), for `POST /v1/seal/context-tools`: the envelope
    /// is a `tools/list` request verified as a tool call's is (the session
    /// by its token, its status, its expiry, the signature, the replay
    /// window), its `params._meta.contexts` the choices. A session whose
    /// execution has a record is refused: an agent's run lists its own
    /// tools. Each named server known to the node and chosen with a binding
    /// is listed by the gateway with that binding's credential (D15's rules:
    /// the person's own active binding for the server, no grant); a server
    /// chosen `null`, or not named, is listed with none, so no grant path
    /// opens it. Only those servers' `<server>.<tool>` tools the session's
    /// security context permits are answered, and under an operator
    /// escalation those the person's plan context permits too, as a call's
    /// are (Zaru ADR-0069 D7). A session whose escalation has ended is
    /// refused as its calls are (AEGIS ADR-129 D19).
    pub async fn list_context_tools(
        &self,
        envelope: &(impl EnvelopeVerifier + Send + Sync),
        meta: Option<&Value>,
    ) -> Result<ContextToolListing, SealSessionError> {
        let mut session = self
            .seal_session_repo
            .find_active_by_security_token(envelope.security_token())
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!("session repository lookup failed: {e}"))
            })?
            .ok_or(SealSessionError::SessionInactive(
                crate::domain::seal_session::SessionStatus::Expired,
            ))?;
        verify_listing_envelope(&mut session, envelope)?;
        self.seal_middleware
            .check_replay(&session, envelope)
            .await?;
        self.tenant_stands(&session).await?;
        let mut admitting = vec![session.security_context.clone()];
        if self.active_session_escalation(&session).await?.is_some()
            && session.user_id.is_some()
            && session.workload.is_none()
        {
            admitting.extend(self.escalated_plan(session.zaru_tier.as_deref()).await?);
        }
        let choices = match meta {
            Some(meta) => super::context_args::parse_contexts(meta)?,
            None => None,
        }
        .map(|choices| self.resolve_former_contexts(choices))
        .transpose()?
        .unwrap_or_default();
        // AEGIS ADR-140 D12, D10: the conversation's profile, one id, never
        // beside chosen contexts; its active bindings are the choices.
        let profile = match meta {
            Some(meta) => super::context_args::parse_meta_profile(meta)?,
            None => None,
        };
        // A record that cannot be read is refused too, never listed as a
        // conversation's (aegis-architecture ITEM-316).
        if self.execution_record(session.execution_id).await?.is_some() {
            return Err(SealSessionError::InvalidArguments(
                crate::domain::seal_session::EXECUTION_BOUND_SESSION_MESSAGE.to_string(),
            )
            .answered(CallerAnswer::ExecutionBoundSession));
        }
        let choices = match profile {
            Some(profile) => {
                let contexts = self
                    .profile_contexts(&session.tenant_id, session.user_id.as_deref(), profile)
                    .await?;
                let mut map = serde_json::Map::new();
                for (server, choice) in contexts.servers() {
                    if let crate::domain::execution::ServerChoice::Bindings(ids) = choice {
                        map.insert(
                            server.to_string(),
                            Value::Array(
                                ids.iter()
                                    .map(|id| Value::String(id.0.to_string()))
                                    .collect(),
                            ),
                        );
                    }
                }
                map
            }
            None => choices,
        };
        let own_families = self
            .profile_own_families(&session.tenant_id, session.user_id.as_deref(), profile)
            .await;
        let (mut listed, mut unlisted) = self
            .listed_remote_tools_reporting(
                &session.tenant_id,
                session.user_id.clone(),
                session.agent_id,
                &admitting,
                &choices,
            )
            .await?;
        // AEGIS ADR-137 R8, R9: each own-server binding the conversation
        // named, one listing per binding, and only a server this context
        // and the profile admit. R6: one that cannot be listed is answered
        // with its reason.
        let own_admitting = admitting
            .iter()
            .find(|context| self.admits_own_servers(&context.name))
            .unwrap_or(&session.security_context);
        let own = self
            .listed_own_mcp_tools(
                &session.tenant_id,
                session.user_id.as_deref(),
                own_admitting,
                &choices,
                own_families.as_deref(),
            )
            .await;
        listed.extend(own.tools);
        unlisted.extend(own.unlisted);
        // AEGIS ADR-140 D7: and only those the profile admits. The choices
        // are the profile's own, read with it, so they add nothing to it.
        if let Some(profile) = profile {
            self.narrow_by_profile(
                &session.tenant_id,
                session.user_id.as_deref(),
                profile,
                &Default::default(),
                &mut listed,
            )
            .await;
        }
        Ok(ContextToolListing {
            tools: listed,
            unlisted,
            stale: own.stale,
        })
    }

    /// The families a profile admits, when a profile is in effect. `None`
    /// means no profile, so every own server the context admits may be
    /// listed. An unreadable profile admits none.
    async fn profile_own_families(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        profile: Option<uuid::Uuid>,
    ) -> Option<Vec<String>> {
        let profile = profile?;
        let Some(profiles) = self.run_profiles.as_ref() else {
            return Some(Vec::new());
        };
        match profiles.admission_of(tenant_id, person, profile).await {
            Ok(admission) => Some(admission.families),
            Err(_) => Some(Vec::new()),
        }
    }

    /// One `ListTools` per own-server binding `choices` names (AEGIS ADR-137
    /// R8). A context that does not admit own servers, a profile that does
    /// not name the server, and another person's personal binding list
    /// nothing and are not dialled. The secret JSON is not on the request.
    /// Each binding whose tools could not be listed, its binding unreadable
    /// or its listing refused, is answered in `unlisted` with its reason
    /// (R6), and logged; one whose last good listing stands in for it, in
    /// `stale` with that listing's age (own-servers-antifragile (b),
    /// [`super::own_listings`]): a binding listed well within the last
    /// minute, or whose server asked to wait, is not dialled.
    async fn listed_own_mcp_tools(
        &self,
        tenant_id: &TenantId,
        user_id: Option<&str>,
        security_context: &crate::domain::security_context::SecurityContext,
        choices: &serde_json::Map<String, Value>,
        admitted_families: Option<&[String]>,
    ) -> OwnServersListing {
        use super::own_listings::{ListingKey, ListingPlan};
        let mut answer = OwnServersListing::default();
        if !self.admits_own_servers(&security_context.name) {
            return answer;
        }
        let (Some(user_id), Some(source)) = (user_id, self.tool_credentials.as_ref()) else {
            return answer;
        };
        if self.seal_gateway_url.is_none() || !self.gateway_channel_is_confidential() {
            return answer;
        }
        for (server, choice) in choices {
            if self.remote_tool_servers.iter().any(|name| name == server)
                || crate::infrastructure::tool_router::is_builtin_family(server)
            {
                continue;
            }
            if admitted_families
                .is_some_and(|families| !families.iter().any(|family| family == server))
            {
                continue;
            }
            for id in chosen_binding_ids(choice) {
                let handover = match source
                    .own_mcp_handover(tenant_id, user_id, server, Some(id))
                    .await
                {
                    Ok(Some(handover)) => handover,
                    Ok(None) => {
                        // AEGIS ADR-137 R6, R8: told, never only left out
                        // (Zaru conversations 028bd229, 0811e115).
                        tracing::warn!(
                            server = %server,
                            binding_id = %id.0,
                            tenant_id = %tenant_id.as_str(),
                            "a chosen own server's binding is not one this session may use in its tenant; its tools are not listed"
                        );
                        answer.unlisted.push(UnlistedServer {
                            server: server.clone(),
                            binding_id: id.0.to_string(),
                            code: CONNECTION_NOT_USABLE_HERE.to_string(),
                            message: connection_not_usable_sentence(server, tenant_id),
                            retry_after_seconds: None,
                        });
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(
                            server = %server,
                            error = %e,
                            "an own server's binding could not be read; its tools are not listed"
                        );
                        answer.unlisted.push(unlisted_server(
                            server,
                            &id,
                            &own_server_unresolved(server, &e),
                        ));
                        continue;
                    }
                };
                let label = handover.label.clone();
                let key = ListingKey {
                    binding_id: id.0.to_string(),
                    server: server.clone(),
                    server_url: handover.server_url.clone(),
                };
                let now = chrono::Utc::now();
                let tools = match self.own_listings.plan(&key, now) {
                    ListingPlan::Fresh(tools) => tools,
                    ListingPlan::Held { refusal, last_good } => {
                        tracing::info!(
                            server = %server,
                            code = %refusal.code,
                            retry_after_seconds = ?refusal.retry_after_seconds,
                            "an own server asked to wait; it is not dialled before then"
                        );
                        match last_good {
                            Some((tools, at)) => {
                                answer
                                    .stale
                                    .push(stale_listing(server, &id, at, now, refusal));
                                tools
                            }
                            None => {
                                answer.unlisted.push(UnlistedServer {
                                    server: server.clone(),
                                    binding_id: id.0.to_string(),
                                    code: refusal.code,
                                    message: refusal.message,
                                    retry_after_seconds: refusal.retry_after_seconds,
                                });
                                continue;
                            }
                        }
                    }
                    ListingPlan::Dial => {
                        let request = ListToolsRequest {
                            tenant_id: tenant_id.as_str().to_string(),
                            acting: Some(ActingIdentity {
                                user_id: user_id.to_string(),
                                agent_id: String::new(),
                                workflow_id: String::new(),
                            }),
                            bound_servers: vec![
                                crate::infrastructure::seal_gateway_proto::BoundServer {
                                    server: server.clone(),
                                    credential: None,
                                    server_url: handover.server_url,
                                    credential_headers: handover
                                        .headers
                                        .iter()
                                        .map(|(name, value)| {
                                            crate::infrastructure::seal_gateway_proto::Header {
                                                name: name.clone(),
                                                value: value.clone(),
                                            }
                                        })
                                        .collect(),
                                },
                            ],
                            policy: None,
                        };
                        match self
                            .list_gateway_tools(request, GATEWAY_LIST_TOOLS_TIMEOUT)
                            .await
                        {
                            Ok(tools) => {
                                let own: Vec<ToolSummary> = tools
                                    .into_iter()
                                    .filter(|item| {
                                        self.own_server_family(&item.name) == Some(server.as_str())
                                    })
                                    .collect();
                                self.own_listings.listed(key, own.clone(), now);
                                own
                            }
                            Err(e) => {
                                let unlisted = unlisted_server(server, &id, &e);
                                let refusal = ListingRefusal {
                                    code: unlisted.code.clone(),
                                    message: unlisted.message.clone(),
                                    retry_after_seconds: unlisted.retry_after_seconds,
                                };
                                let kept = match listing_refusal(&e) {
                                    Some(refusal) => self.own_listings.refused(key, &refusal, now),
                                    None => self.own_listings.last_good(&key, now),
                                };
                                match kept {
                                    Some((tools, at)) => {
                                        tracing::warn!(
                                            server = %server,
                                            error = %e,
                                            listed_at = %at,
                                            "SEAL gateway tool enumeration of an own server failed; its last good listing is answered, marked with its age"
                                        );
                                        answer
                                            .stale
                                            .push(stale_listing(server, &id, at, now, refusal));
                                        tools
                                    }
                                    None => {
                                        tracing::warn!(
                                            server = %server,
                                            error = %e,
                                            "SEAL gateway tool enumeration of an own server failed; its tools are not listed"
                                        );
                                        answer.unlisted.push(unlisted);
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                };
                for mut item in tools {
                    if self.own_server_family(&item.name) != Some(server.as_str()) {
                        continue;
                    }
                    if !self.permits_tool(security_context, &item.name) {
                        continue;
                    }
                    // ADR-137 Update 2026-12-05 N4: the model reads the
                    // server's label and its full name with each tool.
                    item.description = crate::domain::own_mcp::own_tool_description(
                        &label,
                        server,
                        &item.description,
                    );
                    answer.tools.push(Self::gateway_tool_metadata(item));
                }
            }
        }
        answer
    }

    /// The tools of each remote server `choices` names with a binding,
    /// listed by the gateway with that binding's credential (Zaru ADR-0055
    /// D15's rules: the person's own active binding for the server, no
    /// grant), each a `<server>.<tool>` the security context permits. A
    /// server chosen `null`, or not named, is listed with none. Nothing on a
    /// node without a gateway.
    ///
    /// A person's listing is kept for a minute ([`super::person_listings`]):
    /// the same person, security context and choice of bindings is answered
    /// from it without a dial. A listing in which a chosen server went
    /// unlisted is not kept.
    async fn listed_remote_tools(
        &self,
        tenant_id: &TenantId,
        user_id: Option<String>,
        agent_id: AgentId,
        security_context: &crate::domain::security_context::SecurityContext,
        choices: &serde_json::Map<String, Value>,
    ) -> Result<Vec<crate::infrastructure::tool_router::ToolMetadata>, SealSessionError> {
        let key = user_id
            .as_ref()
            .map(|user| super::person_listings::PersonListingKey {
                tenant: tenant_id.as_str().to_string(),
                user: user.clone(),
                security_context: security_context.name.clone(),
                choices: Value::Object(choices.clone()).to_string(),
            });
        if let Some(tools) = key
            .as_ref()
            .and_then(|key| self.person_listings.fresh(key, std::time::Instant::now()))
        {
            return Ok(tools);
        }
        let (listed, unlisted) = self
            .listed_remote_tools_reporting(
                tenant_id,
                user_id,
                agent_id,
                std::slice::from_ref(security_context),
                choices,
            )
            .await?;
        if let (Some(key), true) = (key, unlisted.is_empty()) {
            self.person_listings
                .listed(key, listed.clone(), std::time::Instant::now());
        }
        Ok(listed)
    }

    /// [`Self::listed_remote_tools`], and beside the tools each chosen
    /// binding whose tools could not be listed, with the reason: its
    /// credential unreadable, or the gateway's enumeration of its server
    /// refused, failed or timed out (AEGIS ADR-137 R6, R8, told for every
    /// chosen server, the platform's own as well as a person's). Each chosen
    /// server is listed by its own request, all at once, so one slow or
    /// failing server neither delays nor hides another. A tool any of
    /// `security_contexts` permits is answered.
    async fn listed_remote_tools_reporting(
        &self,
        tenant_id: &TenantId,
        user_id: Option<String>,
        agent_id: AgentId,
        security_contexts: &[crate::domain::security_context::SecurityContext],
        choices: &serde_json::Map<String, Value>,
    ) -> Result<RemoteListing, SealSessionError> {
        // Every server the node knows: the bindings the call chose, else none.
        let mut every_server = serde_json::Map::new();
        for server in &self.remote_tool_servers {
            let choice = match choices.get(server) {
                Some(chosen @ (Value::String(_) | Value::Array(_))) => chosen.clone(),
                _ => Value::Null,
            };
            every_server.insert(server.clone(), choice);
        }
        let contexts = crate::domain::execution::ExecutionContexts::from_value(Some(
            &Value::Object(every_server),
        ));
        let chosen: Vec<&str> = self
            .remote_tool_servers
            .iter()
            .map(String::as_str)
            .filter(|server| contexts.is_filled(server))
            .collect();
        if chosen.is_empty() || self.seal_gateway_url.is_none() {
            return Ok((Vec::new(), Vec::new()));
        }
        let acting = GatewayActing {
            user_id,
            agent_id,
            workflow_id: None,
            contexts,
            has_execution_record: false,
            app: None,
        };
        let (bound_servers, mut unlisted) = self.bound_servers(tenant_id, &acting, None).await;
        let proto_acting = acting.to_proto();
        let listings = bound_servers.into_iter().map(|bound| {
            let server = bound.server.clone();
            let listing = ListToolsRequest {
                tenant_id: tenant_id.as_str().to_string(),
                acting: Some(proto_acting.clone()),
                bound_servers: vec![bound],
                policy: None,
            };
            async move {
                let answer = self
                    .list_gateway_tools(listing, GATEWAY_LIST_TOOLS_TIMEOUT)
                    .await;
                (server, answer)
            }
        });
        let mut listed = Vec::new();
        for (server, answer) in futures::future::join_all(listings).await {
            // The gateway leaves out a registered server it could not list
            // and answers the rest (its reason in its own log), so a listing
            // holding none of the server's tools is a failure to list it.
            let failure = match answer {
                Ok(tools) => {
                    let before = listed.len();
                    listed.extend(
                        tools
                            .into_iter()
                            .filter(|tool| {
                                self.remote_tool_of(&tool.name)
                                    .is_some_and(|(of, _)| of == server)
                            })
                            .map(Self::gateway_tool_metadata),
                    );
                    if listed.len() > before {
                        continue;
                    }
                    SealSessionError::UpstreamUnavailable(format!(
                        "The '{server}' server listed no tools just now. Ask again in a moment."
                    ))
                }
                Err(e) => e,
            };
            tracing::warn!(
                server = %server,
                error = %failure,
                "SEAL gateway tool enumeration of a chosen remote server failed; its tools are not listed"
            );
            if let Some(ContextChoice::Binding(id)) = acting.contexts.server(&server).single() {
                unlisted.push(unlisted_server(&server, &id, &failure));
            }
        }
        let (per_binding, per_binding_unlisted) =
            self.listed_per_binding(tenant_id, &acting, None).await;
        listed.extend(per_binding);
        unlisted.extend(per_binding_unlisted);
        let listed: Vec<_> = listed
            .into_iter()
            .filter(|tool| {
                self.remote_tool_of(&tool.name)
                    .is_some_and(|(server, _)| chosen.contains(&server))
                    && security_contexts
                        .iter()
                        .any(|context| context.permits_tool_name(&tool.name))
            })
            .collect();
        Ok((listed, unlisted))
    }

    /// The workflow whose run `execution_id` is a state of, if any.
    async fn workflow_of(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_id: &TenantId,
    ) -> Option<uuid::Uuid> {
        let workflow_executions = self.workflow_execution_repo.as_ref()?;
        let execution = self
            .execution_service
            .get_execution_unscoped(execution_id)
            .await
            .ok()?;
        let workflow_execution_id = execution.input.workflow_execution_id?;
        workflow_executions
            .find_by_id_for_tenant(
                tenant_id,
                crate::domain::execution::ExecutionId(workflow_execution_id),
            )
            .await
            .ok()
            .flatten()
            .map(|run| run.workflow_id.as_uuid())
    }

    /// The registered remote server `tool_name` belongs to, by the server's
    /// own name, and the tool's own name on it (`<server>.<tool>`; a
    /// server's name has no dot). A tool named by a former name of the
    /// server is the server's (Carbon Forge ADR-0198, Update of 2026-10-21,
    /// R3 step 1).
    pub(super) fn remote_tool_of<'s, 'a>(
        &'s self,
        tool_name: &'a str,
    ) -> Option<(&'s str, &'a str)> {
        let (server, tool) = tool_name.split_once('.')?;
        if tool.is_empty() {
            return None;
        }
        let server = self.remote_tool_former_names.current(server);
        self.remote_tool_servers
            .iter()
            .find(|name| name.as_str() == server)
            .map(|name| (name.as_str(), tool))
    }

    /// The remote server a run's tree lives on (AEGIS ADR-147), by its own
    /// name, as `spec.trees.server` and `seal_gateway.remote_servers`
    /// resolve it; `None` when the node has none.
    pub(super) fn run_tree_server(&self) -> Option<&str> {
        self.run_tree_server.name()
    }

    /// [`Self::run_tree_server`], or the refusal naming `spec.trees.server`
    /// when the node has none.
    pub(super) fn run_tree_server_or_refusal(&self) -> Result<&str, SealSessionError> {
        match &self.run_tree_server {
            crate::domain::run_tree::RunTreeServer::Server(name) => Ok(name),
            crate::domain::run_tree::RunTreeServer::Unresolved(sentence) => {
                Err(SealSessionError::ConfigurationError(sentence.clone()))
            }
        }
    }

    /// The name a person reads the remote server `server` by: its
    /// configured `display_name`, or `server`.
    pub(super) fn server_display_name<'a>(&'a self, server: &'a str) -> &'a str {
        self.remote_tool_display_names
            .get(server)
            .map(String::as_str)
            .unwrap_or(server)
    }

    /// `Ok` when a call of `user_id` in `tenant_id` may look for a credential
    /// for `server`: in a team's workspace, while the person acts in it. Asked
    /// before a choice is read, so a refusal names no connection. A team or a
    /// membership that cannot be read is a fault of this node and is
    /// answered as one. A workload is no person and is not asked.
    async fn may_look_for_credential(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        server: &str,
    ) -> Result<(), SealSessionError> {
        use crate::application::active_member::NotActive;
        if crate::domain::workload_identity_exchange::is_machine_subject(tenant_id, user_id) {
            return Ok(());
        }
        let Err(reason) = self.person_acts_now(tenant_id, user_id).await else {
            return Ok(());
        };
        tracing::warn!(
            tenant_id = %tenant_id.as_str(),
            server = %server,
            %reason,
            "a call in a team's workspace looks for no credential"
        );
        Err(match reason {
            NotActive::TeamUnread(_) | NotActive::MembershipUnread(_) => {
                SealSessionError::InternalError(format!(
                    "whether the person acts in the workspace could not be read: {reason}"
                ))
                .answered(CallerAnswer::Internal(InternalFailure::Unavailable))
            }
            NotActive::NoStore
            | NotActive::NoTeam
            | NotActive::TeamNotActive
            | NotActive::NotAMember => binding_required(
                format!(
                    "This tool needs your own credential for '{server}', and it is used in a team's workspace only while the team is active and you are an active member of it."
                ),
                None,
            ),
        })
    }

    /// The acting user's credential for `server` (AEGIS ADR-132 H1, H3,
    /// H6), or the refusal `CREDENTIAL_BINDING_REQUIRED`: for a run with no
    /// recorded person, saying so; for a run that named nothing for the
    /// server, with the sentence and `needs` of Zaru ADR-0071 D1 (e), since
    /// a run reaches a connection only when its profile or its chosen
    /// bindings name it, whatever is granted; for an execution whose dispatch
    /// chose none for the server, or chose a binding that is not the user's
    /// own active one for it (Zaru ADR-0055 D15). With a chosen set, the
    /// call's `_context` picks the binding (ADR-132 Update (13) S11e). No
    /// other credential path is tried.
    ///
    /// A workflow run's own Carbon Forge call (`carries` the execution
    /// token) resolves the run's execution token kept for `execution_id`,
    /// never the binding, and is refused when the run holds none (AEGIS
    /// ADR-147 Update `execution-token-2026-10-17` X3).
    async fn credential_for(
        &self,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        server: &str,
        context_argument: Option<&Value>,
        execution_id: crate::domain::execution::ExecutionId,
        carries: CallCredential,
    ) -> Result<SensitiveString, SealSessionError> {
        let Some(user_id) = acting.user_id.as_deref() else {
            return Err(binding_required(format!(
                "This tool needs your own credential for '{server}', and no person is recorded for this run."
            ), None));
        };
        let source = self.tool_credentials.as_ref().ok_or_else(|| {
            SealSessionError::InternalError(format!(
                "no credential source is configured for the remote tool server '{server}'"
            ))
            .answered(CallerAnswer::Internal(InternalFailure::Unavailable))
        })?;
        if carries != CallCredential::BindingToRevoke {
            self.may_look_for_credential(tenant_id, user_id, server)
                .await?;
        }
        if carries == CallCredential::ExecutionToken && self.run_tree_server() == Some(server) {
            // The token was given for the run's person, so it is carried as
            // long as their connection is. A run a workload started has none.
            if !crate::domain::workload_identity_exchange::is_machine_subject(tenant_id, user_id) {
                if let Err(reason) = self.person_acts_now(tenant_id, user_id).await {
                    tracing::warn!(
                        execution_id = %execution_id,
                        %reason,
                        "a run in a team's workspace does not carry its token"
                    );
                    return Err(binding_required(
                        "This run cannot use its person's connections in this workspace now."
                            .to_string(),
                        None,
                    ));
                }
            }
            return match source
                .execution_token(tenant_id, user_id, execution_id.0)
                .await
            {
                Ok(Some(token)) => Ok(token.secret),
                Ok(None) => Err(binding_required(
                    crate::domain::execution_token::RUN_HOLDS_NO_EXECUTION_TOKEN.to_string(),
                    None,
                )),
                Err(e) => Err(SealSessionError::InternalError(format!(
                    "resolving the execution token of the run for '{server}' failed: {e}"
                ))),
            };
        }
        let context = match acting.contexts.server(server) {
            // Zaru ADR-0069 D4: a call that belongs to no execution and chose
            // nothing (a remote client acting as its person) carries the
            // person's own newest active binding for the server, no grant
            // needed; inside an execution D15's grant path stands.
            ServerChoice::NotGiven if !acting.has_execution_record => {
                return match source
                    .own_server_credential(tenant_id, user_id, server)
                    .await
                {
                    Ok(Some(credential)) => Ok(credential),
                    Ok(None) => Err(binding_required(
                        crate::application::credential_service::not_connected_sentence(
                            self.server_display_name(server),
                        ),
                        Some(server),
                    )),
                    Err(e) => Err(SealSessionError::InternalError(format!(
                        "resolving the credential for the remote tool server '{server}' failed: {e}"
                    ))),
                };
            }
            // Zaru ADR-0071 D1 (a), (b), (e): a run that named nothing for
            // the server reaches none of its person's bindings.
            ServerChoice::NotGiven => {
                return Err(binding_required_needing(
                    crate::application::credential_service::no_profile_names_sentence(
                        self.server_display_name(server),
                    ),
                    crate::domain::seal_session::RefusalNeeds::profile(None),
                ));
            }
            ServerChoice::None => ContextChoice::None,
            ServerChoice::Bindings(chosen) => {
                self.pick_binding(tenant_id, user_id, server, &chosen, context_argument)
                    .await?
            }
        };
        let actor = ToolCallActor {
            tenant_id,
            user_id,
            agent_id: acting.agent_id,
            workflow_id: acting.workflow_id,
            context,
        };
        // AEGIS ADR-150 V5: a call inside a run reads the binding's value for
        // the run's person and the execution, and its use is recorded.
        let resolved = if carries == CallCredential::BindingToRevoke {
            source
                .credential_to_revoke_with(&actor, server, execution_id.0)
                .await
        } else if acting.has_execution_record {
            source
                .run_tool_server_credential(&actor, server, execution_id.0)
                .await
        } else {
            source.tool_server_credential(&actor, server).await
        };
        match resolved {
            Ok(Some(credential)) => Ok(credential),
            Ok(None) => Err(binding_required(
                match context {
                ContextChoice::Binding(id) if source.is_gone(&id).await.unwrap_or(false) => format!(
                    "This tool needs your own credential for '{server}', and the one chosen for this run no longer exists."
                ),
                ContextChoice::Binding(_) => format!(
                    "This tool needs your own credential for '{server}', and the one chosen for this run is not an active credential of yours for it."
                ),
                ContextChoice::None | ContextChoice::NotGiven => format!(
                    "This tool needs your own credential for '{server}', and none was chosen for this run."
                ),
                },
                None,
            )),
            Err(e) => Err(SealSessionError::InternalError(format!(
                "resolving the credential for the remote tool server '{server}' failed: {e}"
            ))),
        }
    }

    /// The binding of `chosen` a call of `server`'s tool uses (AEGIS ADR-132
    /// Update (13) S11e): with one, that one, unless `_context` names
    /// another; with several, the one whose name `_context` gives. A
    /// chosen binding that resolves no name is named by its first eight hex
    /// digits. Refused with the binding-required code otherwise.
    pub(super) async fn pick_binding(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        server: &str,
        chosen: &[crate::domain::credential::CredentialBindingId],
        context_argument: Option<&Value>,
    ) -> Result<ContextChoice, SealSessionError> {
        if let ([only], None) = (chosen, context_argument) {
            return Ok(ContextChoice::Binding(*only));
        }
        let named = match &self.tool_credentials {
            Some(source) => source
                .context_bindings(tenant_id, user_id, server)
                .await
                .map_err(|e| {
                    SealSessionError::InternalError(format!(
                        "naming the chosen contexts of the remote tool server '{server}' failed: {e}"
                    ))
                })?,
            None => Vec::new(),
        };
        let names: Vec<(crate::domain::credential::CredentialBindingId, String)> = chosen
            .iter()
            .map(|id| {
                let name = named
                    .iter()
                    .find(|b| &b.id == id)
                    .map(|b| b.name.clone())
                    .unwrap_or_else(|| binding_digits(id));
                (*id, name)
            })
            .collect();
        let listed = names
            .iter()
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let Some(given) = context_argument else {
            return Err(binding_required(format!(
                "This tool reaches several of your '{server}' contexts; say which in '{CONTEXT_ARGUMENT}': {listed}."
            ), None));
        };
        let given = match given {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        match names.iter().find(|(_, name)| *name == given) {
            Some((id, _)) => Ok(ContextChoice::Binding(*id)),
            None => {
                let shown: String = given
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(CONTEXT_SHOWN_MAX_CHARS)
                    .collect();
                Err(binding_required(format!(
                    "'{shown}' is not one of the '{server}' contexts chosen for this run; choose one of: {listed}."
                ), None))
            }
        }
    }

    /// Whether the configured gateway address is a TLS one: a person's
    /// credential rides only such a channel (AEGIS ADR-132 H8).
    pub(super) fn gateway_channel_is_confidential(&self) -> bool {
        self.seal_gateway_url
            .as_deref()
            .is_some_and(gateway_url_is_tls)
    }

    /// Call `tool` of the remote MCP server `server` through the gateway's
    /// `InvokeTool` (AEGIS ADR-132 H1, H2, H4): the tenant, the acting
    /// identity, the server, the tool, the arguments as given and the acting
    /// user's resolved credential, which the gateway presents to the server
    /// for this call only. The server's `tools/call` result passes back
    /// unchanged. Nothing is sent when there is no credential to send, or
    /// when the gateway's address is plaintext.
    #[allow(clippy::too_many_arguments)]
    async fn invoke_remote_tool(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        server: &str,
        tool: &str,
        args: serde_json::Value,
        context_argument: Option<serde_json::Value>,
        carries: CallCredential,
    ) -> Result<serde_json::Value, SealSessionError> {
        let tool_name = format!("{server}.{tool}");
        let credential = self
            .credential_for(
                tenant_id,
                acting,
                server,
                context_argument.as_ref(),
                execution_id,
                carries,
            )
            .await?;
        if !self.gateway_channel_is_confidential() {
            tracing::error!(
                server = %server,
                tool = %tool_name,
                "a remote tool call would carry the acting user's credential to the SEAL gateway \
                 over a plaintext channel; nothing was sent. Configure seal_gateway.url as an \
                 https address (and seal_gateway.ca_cert_path for a private CA)"
            );
            return Err(SealSessionError::InternalError(format!(
                "the SEAL gateway channel is not confidential; the call of '{tool_name}' was not sent"
            ))
            .answered(CallerAnswer::CredentialChannelNotConfidential));
        }

        let mut client = self.connect_gateway().await?;
        let mut request = tonic::Request::new(InvokeToolRequest {
            execution_id: execution_id.to_string(),
            tenant_id: tenant_id.as_str().to_string(),
            acting: Some(acting.to_proto()),
            server: server.to_string(),
            tool: tool.to_string(),
            arguments_json: args.to_string(),
            credential: Some(ResolvedCredential {
                kind: CredentialKind::BearerToken as i32,
                value: credential.expose().to_string(),
            }),
            server_url: String::new(),
            credential_headers: Vec::new(),
            policy: None,
        });
        drop(credential);
        self.authorize_gateway_request(&mut request).await?;
        let response =
            match tokio::time::timeout(GATEWAY_INVOKE_TIMEOUT, client.invoke_tool(request)).await {
                Ok(Ok(resp)) => resp.into_inner(),
                Ok(Err(status)) => return Err(gateway_refusal("invoke_tool", &tool_name, &status)),
                Err(_) => {
                    return Err(SealSessionError::InternalError(format!(
                        "seal tooling gateway invoke_tool timeout after {}s",
                        GATEWAY_INVOKE_TIMEOUT.as_secs()
                    )));
                }
            };
        parse_gateway_result(&response.result_json)
    }

    /// Call `tool_name` on the SEAL gateway. The tool goes by the kind the
    /// gateway lists it under for this tenant: a CLI tool to `InvokeCli`
    /// (it needs the execution's FSAL mounts), any other to
    /// `InvokeWorkflow`. A tool the gateway does not list is answered as one
    /// that does not exist, and nothing is invoked. A refusal the gateway
    /// answers reaches the caller by its code (AEGIS ADR-132 H5).
    pub(super) async fn invoke_seal_gateway_internal_grpc(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
        tool_name: &str,
        args: serde_json::Value,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        // The run's security context, by name: a CLI tool's call names it so
        // the gateway resolves the context's credential and policy for it.
        security_context: &str,
    ) -> Result<serde_json::Value, SealSessionError> {
        if let Some((server, tool)) = self.remote_tool_of(tool_name) {
            // AEGIS ADR-132 Update (13) S11e: `_context` says which chosen
            // binding the call uses; it is taken out here, after the
            // narrative's requested line, and never reaches the gateway.
            let mut args = args;
            let context_argument = args
                .as_object_mut()
                .and_then(|arguments| arguments.remove(CONTEXT_ARGUMENT));
            return self
                .invoke_remote_tool(
                    execution_id,
                    tenant_id,
                    acting,
                    server,
                    tool,
                    args,
                    context_argument,
                    CallCredential::Binding,
                )
                .await;
        }
        let listing = ListToolsRequest {
            tenant_id: tenant_id.as_str().to_string(),
            acting: Some(acting.to_proto()),
            bound_servers: Vec::new(),
            policy: None,
        };
        let listed = self
            .list_gateway_tools(listing, GATEWAY_INVOKE_TIMEOUT)
            .await?
            .into_iter()
            .find(|tool| tool.name == tool_name);
        let Some(listed) = listed else {
            return Err(tool_not_found(tool_name));
        };

        let mut client = self.connect_gateway().await?;
        if listed.kind == "cli" {
            let subcommand = args
                .get("subcommand")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    SealSessionError::InvalidArguments(
                        "CLI tool invocation requires 'subcommand' string".to_string(),
                    )
                })?
                .to_string();
            let cli_args = args
                .get("args")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default();

            let fsal_mounts = self
                .volume_registry
                .find_all_by_execution(execution_id)
                .into_iter()
                .map(|ctx| FsalMount {
                    volume_id: ctx.volume_id.to_string(),
                    mount_path: ctx.mount_point.to_string_lossy().to_string(),
                    read_only: ctx.policy.write.is_empty(),
                    remote_path: ctx.remote_path.clone(),
                })
                .collect::<Vec<FsalMount>>();

            if fsal_mounts.is_empty() {
                return Err(SealSessionError::InternalError(format!(
                    "No FSAL mounts registered for execution {execution_id}"
                )));
            }

            let mut request = tonic::Request::new(InvokeCliRequest {
                execution_id: execution_id.to_string(),
                tool_name: tool_name.to_string(),
                subcommand,
                args: cli_args,
                fsal_mounts,
                tenant_id: tenant_id.as_str().to_string(),
                acting: Some(acting.to_proto()),
                sealed_credential: None,
                security_context: security_context.to_string(),
                policy: None,
            });
            self.authorize_gateway_request(&mut request).await?;
            let response = match tokio::time::timeout(
                GATEWAY_INVOKE_TIMEOUT,
                client.invoke_cli(request),
            )
            .await
            {
                Ok(Ok(resp)) => resp.into_inner(),
                Ok(Err(status)) => return Err(gateway_refusal("invoke_cli", tool_name, &status)),
                Err(_) => {
                    return Err(SealSessionError::InternalError(format!(
                        "seal tooling gateway invoke_cli timeout after {}s",
                        GATEWAY_INVOKE_TIMEOUT.as_secs()
                    )));
                }
            };

            return Ok(serde_json::json!({
                "exit_code": response.exit_code,
                "stdout": response.stdout,
                "stderr": response.stderr
            }));
        }

        let mut request = tonic::Request::new(InvokeWorkflowRequest {
            execution_id: execution_id.to_string(),
            workflow_name: tool_name.to_string(),
            input_json: args.to_string(),
            zaru_user_token: String::new(),
            tenant_id: tenant_id.as_str().to_string(),
            acting: Some(acting.to_proto()),
            policy: None,
        });
        self.authorize_gateway_request(&mut request).await?;
        let response =
            match tokio::time::timeout(GATEWAY_INVOKE_TIMEOUT, client.invoke_workflow(request))
                .await
            {
                Ok(Ok(resp)) => resp.into_inner(),
                Ok(Err(status)) => {
                    return Err(gateway_refusal("invoke_workflow", tool_name, &status))
                }
                Err(_) => {
                    return Err(SealSessionError::InternalError(format!(
                        "seal tooling gateway invoke_workflow timeout after {}s",
                        GATEWAY_INVOKE_TIMEOUT.as_secs()
                    )));
                }
            };

        parse_gateway_result(&response.result_json)
    }
}

/// Whether `gateway_url` names a TLS endpoint (`https`).
pub(super) fn gateway_url_is_tls(gateway_url: &str) -> bool {
    url::Url::parse(gateway_url).is_ok_and(|url| url.scheme() == "https")
}

/// The gRPC metadata key in which the SEAL gateway carries a refusal's
/// AEGIS ADR-035 R5 code; the status message is the caller-facing text.
pub(super) const REFUSAL_CODE_METADATA: &str = "seal-refusal-code";

/// The gRPC metadata key in which the gateway relays the seconds a
/// rate-limited remote server asked the caller to wait (AEGIS ADR-137 R6).
pub(super) const RETRY_AFTER_METADATA: &str = "seal-retry-after";

/// The answer for a tool nothing serves: the caller's tool name, never the
/// node's tool list.
pub(super) fn tool_not_found(tool_name: &str) -> SealSessionError {
    SealSessionError::InternalError(format!("Tool not found: {tool_name}")).answered(
        crate::domain::seal_session::CallerAnswer::NotFound(format!(
            "Not found: tool '{tool_name}'."
        )),
    )
}

/// The result a gateway invocation answered, as JSON (`{}` when empty).
fn parse_gateway_result(result_json: &str) -> Result<serde_json::Value, SealSessionError> {
    if result_json.is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(result_json).map_err(|e| SealSessionError::InternalError(e.to_string()))
}

/// What a chosen binding of `server` whose credential could not be read
/// is told: the vault did not answer its value just now, so its tools are
/// not listed this time; nothing the person can change.
fn credential_unreadable(server: &str) -> SealSessionError {
    SealSessionError::UpstreamUnavailable(format!(
        "Your '{server}' credential could not be read just now, so its tools could not be listed. Ask again in a moment."
    ))
}

/// The code of a chosen own server whose binding this session may not use
/// in its tenant (AEGIS ADR-137 R6, R8).
const CONNECTION_NOT_USABLE_HERE: &str = "CONNECTION_NOT_USABLE_HERE";

/// The sentence of [`CONNECTION_NOT_USABLE_HERE`]: the server, the tenant the
/// session acts in, and the two reasons the binding is not usable there,
/// neither of which a retry changes.
fn connection_not_usable_sentence(server: &str, tenant_id: &TenantId) -> String {
    format!(
        "The connection chosen for '{server}' is not one this session may use in tenant {}: it is stored in another workspace, or it holds no usable credential. Asking again will not change this.",
        tenant_id.as_str()
    )
}

/// `server`'s chosen binding `binding` as unlisted because a session acting
/// in `tenant_id` may not use it (Zaru ADR-0085 S3).
fn not_usable_here(
    server: &str,
    binding: &crate::domain::credential::CredentialBindingId,
    tenant_id: &TenantId,
) -> UnlistedServer {
    UnlistedServer {
        server: server.to_string(),
        binding_id: binding.0.to_string(),
        code: CONNECTION_NOT_USABLE_HERE.to_string(),
        message: connection_not_usable_sentence(server, tenant_id),
        retry_after_seconds: None,
    }
}

/// `server`'s binding `binding` as unlisted, by `error`: an upstream refusal
/// carries the gateway's own sentence for the person's server (AEGIS ADR-137
/// R6: "The '`server`' server is limiting requests.", or the generic upstream
/// sentence), every other failure the code and caller-facing sentence of its
/// refusal, an internal failure's detail never.
fn unlisted_server(
    server: &str,
    binding: &crate::domain::credential::CredentialBindingId,
    error: &SealSessionError,
) -> UnlistedServer {
    let refusal = listing_refusal(error).unwrap_or_else(|| {
        let refusal = error.refusal();
        ListingRefusal {
            code: refusal.code.to_string(),
            message: refusal.message,
            retry_after_seconds: None,
        }
    });
    UnlistedServer {
        server: server.to_string(),
        binding_id: binding.0.to_string(),
        code: refusal.code,
        message: refusal.message,
        retry_after_seconds: refusal.retry_after_seconds,
    }
}

/// `server`'s binding `binding` answered from its listing made at `at`, by
/// `refusal`, the reason it was not listed `now`.
fn stale_listing(
    server: &str,
    binding: &crate::domain::credential::CredentialBindingId,
    at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
    refusal: ListingRefusal,
) -> StaleListing {
    StaleListing {
        server: server.to_string(),
        binding_id: binding.0.to_string(),
        listed_at: at,
        age_seconds: (now - at).num_seconds().max(0) as u64,
        code: refusal.code,
        message: refusal.message,
        retry_after_seconds: refusal.retry_after_seconds,
    }
}

/// A listing the gateway refused with an R6 code: the code, the gateway's
/// caller-facing sentence, and the seconds the server asked the caller to
/// wait when it said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ListingRefusal {
    pub code: String,
    pub message: String,
    pub retry_after_seconds: Option<u64>,
}

/// The gateway's refusal of a listing, by its R6 code and sentence (AEGIS
/// ADR-137 R6): kept as the gateway answered it, a rate limit as
/// `RATE_LIMIT_EXCEEDED` with its wait, an upstream failure with the
/// gateway's own sentence. `None` for a failure the gateway did not answer
/// with a code (no gateway, a connect failure, a timeout): the platform did
/// not reach the gateway, which is not the server's refusal.
pub(super) fn listing_refusal(error: &SealSessionError) -> Option<ListingRefusal> {
    match error {
        SealSessionError::UpstreamUnavailable(sentence) => Some(ListingRefusal {
            code: "UPSTREAM_UNAVAILABLE".to_string(),
            message: sentence.clone(),
            retry_after_seconds: None,
        }),
        SealSessionError::Answered {
            answer:
                CallerAnswer::RemoteRateLimited {
                    message,
                    retry_after_seconds,
                },
            ..
        } => Some(ListingRefusal {
            code: "RATE_LIMIT_EXCEEDED".to_string(),
            message: message.clone(),
            retry_after_seconds: *retry_after_seconds,
        }),
        SealSessionError::InternalError(_) | SealSessionError::ConfigurationError(_) => None,
        other => {
            let refusal = other.refusal();
            Some(ListingRefusal {
                code: refusal.code.to_string(),
                message: refusal.message,
                retry_after_seconds: None,
            })
        }
    }
}

/// The operator's line for a CLI tool the platform could not run: the
/// gateway's own words, which name the setting or the key at fault and which
/// the caller is not told.
fn log_cli_tool_not_ready(rpc: &str, tool_name: &str, code: &str, reason: &str) {
    tracing::error!(
        rpc,
        tool = %tool_name,
        code,
        reason,
        "the SEAL gateway refused a CLI tool the platform did not make ready"
    );
}

/// What the caller is answered for a gateway RPC that failed with `status`
/// (AEGIS ADR-132 H5; ADR-035 R5 and its rows for the gateway). A refusal
/// carries its R5 code in [`REFUSAL_CODE_METADATA`] and its caller-facing
/// text as the message, and is answered by that code's row, never as a tool
/// that does not exist. What an agent's inner loop sees (ADR-035 R7) is the
/// `shown` error of each: a refusal the agent cannot cure by retrying (no
/// binding, a refused credential, a tool the server does not have) is shown
/// as a not-found, which the loop feeds back as "not available, do not
/// retry"; the server's own error and a response over the capability's
/// limit, which a narrower call may cure, as invalid arguments with the
/// text; an upstream or rate limit, as the upstream's failure. The four
/// refusals only a CLI tool's call meets (its network, its secret) are
/// answered in the orchestrator's own words, because the gateway's name its
/// settings: a stale key is shown as the upstream's failure, the other three
/// as a not-found. A failure with no code is internal: its detail goes to the
/// operator's log only.
pub(super) fn gateway_refusal(
    rpc: &str,
    tool_name: &str,
    status: &tonic::Status,
) -> SealSessionError {
    let code = status
        .metadata()
        .get(REFUSAL_CODE_METADATA)
        .and_then(|value| value.to_str().ok());
    let message = status.message().to_string();
    let detail = || {
        format!(
            "seal tooling gateway {rpc} refused '{tool_name}' ({}): {message}",
            code.unwrap_or("no code")
        )
    };
    match code {
        Some("CREDENTIAL_BINDING_REQUIRED") => SealSessionError::NotFound(message.clone())
            .answered(CallerAnswer::CredentialBindingRequired { message }),
        Some("CREDENTIAL_REJECTED") => SealSessionError::NotFound(message.clone())
            .answered(CallerAnswer::CredentialRejected { message }),
        Some("REMOTE_TOOL_ERROR") => SealSessionError::InvalidArguments(message.clone())
            .answered(CallerAnswer::RemoteToolError(message)),
        Some("LIMIT_EXCEEDED") => SealSessionError::InvalidArguments(message.clone())
            .answered(CallerAnswer::LimitExceeded(message)),
        Some("EGRESS_NOT_ALLOWED") => {
            let sentence = format!(
                "'{tool_name}' needs the network, and the call's security context lets its tools reach none: use a security context that allows it, or another tool."
            );
            SealSessionError::NotFound(sentence.clone())
                .answered(CallerAnswer::EgressNotAllowed(sentence))
        }
        Some("EGRESS_NOT_CONFIGURED") => {
            log_cli_tool_not_ready(rpc, tool_name, "EGRESS_NOT_CONFIGURED", &message);
            let sentence = format!(
                "'{tool_name}' needs the network, and this platform is not set up to give it any: calling it again will not help, so ask the platform's operator or use another tool."
            );
            SealSessionError::NotFound(sentence.clone())
                .answered(CallerAnswer::EgressNotConfigured(sentence))
        }
        Some("CREDENTIAL_MISSING") => {
            log_cli_tool_not_ready(rpc, tool_name, "CREDENTIAL_MISSING", &message);
            let sentence = format!(
                "'{tool_name}' runs with a stored secret, and the platform sent none with the call: calling it again will not help, so ask the platform's operator or use another tool."
            );
            SealSessionError::NotFound(sentence.clone())
                .answered(CallerAnswer::CredentialMissing(sentence))
        }
        Some("CREDENTIAL_KEY_STALE") => {
            log_cli_tool_not_ready(rpc, tool_name, "CREDENTIAL_KEY_STALE", &message);
            let sentence = format!(
                "'{tool_name}' did not run, because the secret it runs with was sealed to a key that is no longer in use: call it again."
            );
            SealSessionError::UpstreamUnavailable(sentence.clone())
                .answered(CallerAnswer::CredentialKeyStale(sentence))
        }
        Some("CREDENTIAL_CHANNEL_NOT_CONFIDENTIAL") => {
            tracing::error!(
                rpc,
                tool = %tool_name,
                "the SEAL gateway refused a call carrying a credential because its gRPC \
                 listener is plaintext; serve the gateway's gRPC over TLS"
            );
            SealSessionError::InternalError(detail())
                .answered(CallerAnswer::CredentialChannelNotConfidential)
        }
        Some("NOT_FOUND") => {
            SealSessionError::InternalError(format!("Tool not found: {tool_name}"))
                .answered(CallerAnswer::NotFound(message))
        }
        Some("INVALID_ARGUMENTS") => SealSessionError::InvalidArguments(message),
        // AEGIS ADR-137 R6: the inner loop still reads a rate limit as the
        // upstream's failure it may wait out; the caller reads the gateway's
        // own code, sentence and wait.
        Some("RATE_LIMIT_EXCEEDED") => {
            let retry_after_seconds = status
                .metadata()
                .get(RETRY_AFTER_METADATA)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse().ok());
            SealSessionError::UpstreamUnavailable(message.clone()).answered(
                CallerAnswer::RemoteRateLimited {
                    message,
                    retry_after_seconds,
                },
            )
        }
        Some("UPSTREAM_UNAVAILABLE") => SealSessionError::UpstreamUnavailable(message),
        // ADR-137 R5: the gateway's sentence names the server and why it
        // could not be reached, and is the caller's to read.
        Some("SERVICE_UNAVAILABLE") => SealSessionError::InternalError(detail())
            .answered(CallerAnswer::RemoteUnreachable(message)),
        _ => SealSessionError::InternalError(format!(
            "seal tooling gateway {rpc} failed ({:?}): {message}",
            status.code()
        )),
    }
}

fn llm_timeout_seconds_of(agent: &crate::domain::agent::Agent) -> Option<u64> {
    agent
        .manifest
        .spec
        .execution
        .clone()
        .unwrap_or_default()
        .llm_timeout_seconds
}

#[cfg(test)]
mod llm_timeout_tests {
    use super::llm_timeout_seconds_of;
    use crate::domain::agent::{Agent, AgentId, AgentManifest, AgentStatus};

    fn agent(execution: &str) -> Agent {
        let manifest: AgentManifest = serde_yaml::from_str(&format!(
            r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: timeout-test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
{execution}
"#
        ))
        .unwrap();
        Agent {
            id: AgentId::new(),
            tenant_id: crate::domain::tenant::TenantId::default(),
            scope: crate::domain::agent::AgentScope::default(),
            name: manifest.metadata.name.clone(),
            manifest,
            status: AgentStatus::Active,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn the_manifests_llm_timeout_seconds_is_read() {
        let agent = agent("  execution:\n    llm_timeout_seconds: 45\n");
        assert_eq!(llm_timeout_seconds_of(&agent), Some(45));
    }

    /// Unwritten, no number is filled in: the bound is the agent's alias's
    /// (AEGIS ADR-124, Update of 2026-12-17, clause 4).
    #[test]
    fn without_an_execution_block_no_bound_is_read() {
        assert_eq!(llm_timeout_seconds_of(&agent("")), None);
    }
}

impl ToolInvocationService {
    /// The grounding tool `tool` (`cortex.ground`, `get_me`, as
    /// `seal_gateway.remote_servers` names it, AEGIS ADR-136 G14) on the
    /// remote server `server` with `token`, a token a person is storing,
    /// rotating or introspecting (AEGIS ADR-132 (7a) S2):
    /// the gateway's `InvokeTool` with arguments `{}`, the token as the
    /// call's credential and the binding's owner as the acting identity. The
    /// orchestrator makes no connection of its own to the server (H2). The
    /// grounding payload is the response's `grounding_json` when the gateway
    /// answers it (H9a: the `_grounding` the server answered on this call's
    /// `initialize`, with the same token), parsed as JSON, and the result is
    /// then not read, `isError` included; JSON that does not parse is
    /// `INTERNAL_ERROR`. When `grounding_json` is empty, the payload is the
    /// text of the result's first content item, parsed as JSON; a result
    /// that carries none answers `null`, which the caller reads as a
    /// grounding that reports no reach. Nothing is sent over a plaintext
    /// gateway address (H8).
    pub async fn ground_remote_token(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        server: &str,
        tool: &str,
        token: &SensitiveString,
    ) -> Result<serde_json::Value, GroundingRefusal> {
        let tool_name = format!("{server}.{tool}");
        let unreachable = |code: &str, detail: String| GroundingRefusal::Unreachable {
            code: code.to_string(),
            detail,
        };
        if !self.gateway_channel_is_confidential() {
            tracing::error!(
                server = %server,
                "grounding a remote server's token would carry it to the SEAL gateway over a \
                 plaintext channel; nothing was sent. Configure seal_gateway.url as an https \
                 address (and seal_gateway.ca_cert_path for a private CA)"
            );
            return Err(unreachable(
                "CREDENTIAL_CHANNEL_NOT_CONFIDENTIAL",
                format!("the SEAL gateway channel is not confidential; '{tool_name}' was not sent"),
            ));
        }
        let mut client = self
            .connect_gateway()
            .await
            .map_err(|e| unreachable("UPSTREAM_UNAVAILABLE", e.to_string()))?;
        let mut request = tonic::Request::new(InvokeToolRequest {
            execution_id: String::new(),
            tenant_id: tenant_id.as_str().to_string(),
            acting: Some(ActingIdentity {
                user_id: user_id.to_string(),
                agent_id: String::new(),
                workflow_id: String::new(),
            }),
            server: server.to_string(),
            tool: tool.to_string(),
            arguments_json: "{}".to_string(),
            credential: Some(ResolvedCredential {
                kind: CredentialKind::BearerToken as i32,
                value: token.expose().to_string(),
            }),
            server_url: String::new(),
            credential_headers: Vec::new(),
            policy: None,
        });
        self.authorize_gateway_request(&mut request)
            .await
            .map_err(|e| unreachable("SERVICE_UNAVAILABLE", e.to_string()))?;
        let response =
            match tokio::time::timeout(GATEWAY_INVOKE_TIMEOUT, client.invoke_tool(request)).await {
                Ok(Ok(response)) => response.into_inner(),
                Ok(Err(status)) => {
                    let code = status
                        .metadata()
                        .get(REFUSAL_CODE_METADATA)
                        .and_then(|value| value.to_str().ok());
                    return Err(match code {
                        Some(code) => GroundingRefusal::Refused {
                            code: code.to_string(),
                            message: status.message().to_string(),
                        },
                        None => unreachable(
                            "INTERNAL_ERROR",
                            format!(
                            "seal tooling gateway invoke_tool refused '{tool_name}' (no code): {}",
                            status.message()
                        ),
                        ),
                    });
                }
                Err(_) => {
                    return Err(unreachable(
                        "UPSTREAM_UNAVAILABLE",
                        format!(
                            "seal tooling gateway invoke_tool timeout after {}s",
                            GATEWAY_INVOKE_TIMEOUT.as_secs()
                        ),
                    ));
                }
            };
        if !response.grounding_json.is_empty() {
            return serde_json::from_str(&response.grounding_json)
                .map_err(|e| unreachable("INTERNAL_ERROR", e.to_string()));
        }
        let result = parse_gateway_result(&response.result_json)
            .map_err(|e| unreachable("INTERNAL_ERROR", e.to_string()))?;
        grounding_payload(&result)
    }

    /// The family of an own MCP server tool: `<name>.<tool>` whose `<name>`
    /// is not a builtin family and not in `seal_gateway.remote_servers`.
    pub(super) fn own_server_family<'a>(&self, tool_name: &'a str) -> Option<&'a str> {
        let (family, tool) = tool_name.split_once('.')?;
        if tool.is_empty() || crate::infrastructure::tool_router::is_builtin_family(family) {
            return None;
        }
        if self.remote_tool_servers.iter().any(|name| name == family) {
            return None;
        }
        if self
            .node_wide_families
            .lock()
            .is_ok_and(|families| families.contains(family))
        {
            return None;
        }
        Some(family)
    }

    /// `InvokeTool` for a person's, team's, or tenant's own server. The
    /// secret JSON is not on the request. `credential` stays empty; the
    /// substituted headers ride `credential_headers` with `server_url`.
    pub(super) async fn invoke_own_mcp(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        tool_name: &str,
        args: serde_json::Value,
        handover: &crate::domain::own_mcp::OwnMcpHandover,
    ) -> Result<serde_json::Value, SealSessionError> {
        let Some((server, tool)) = tool_name.split_once('.') else {
            return Err(tool_not_found(tool_name));
        };
        if !self.gateway_channel_is_confidential() {
            return Err(SealSessionError::InternalError(format!(
                "the SEAL gateway channel is not confidential; the call of '{tool_name}' was not sent"
            ))
            .answered(CallerAnswer::CredentialChannelNotConfidential));
        }
        let mut client = self.connect_gateway().await?;
        let mut request = tonic::Request::new(InvokeToolRequest {
            execution_id: execution_id.to_string(),
            tenant_id: tenant_id.as_str().to_string(),
            acting: Some(acting.to_proto()),
            server: server.to_string(),
            tool: tool.to_string(),
            arguments_json: args.to_string(),
            credential: None,
            server_url: handover.server_url.clone(),
            credential_headers: handover
                .headers
                .iter()
                .map(
                    |(name, value)| crate::infrastructure::seal_gateway_proto::Header {
                        name: name.clone(),
                        value: value.clone(),
                    },
                )
                .collect(),
            policy: None,
        });
        self.authorize_gateway_request(&mut request).await?;
        let response =
            match tokio::time::timeout(GATEWAY_INVOKE_TIMEOUT, client.invoke_tool(request)).await {
                Ok(Ok(resp)) => resp.into_inner(),
                Ok(Err(status)) => return Err(gateway_refusal("invoke_tool", tool_name, &status)),
                Err(_) => {
                    return Err(SealSessionError::InternalError(format!(
                        "seal tooling gateway invoke_tool timeout after {}s",
                        GATEWAY_INVOKE_TIMEOUT.as_secs()
                    )));
                }
            };
        parse_gateway_result(&response.result_json)
    }

    /// The binding `acting` chose for the own server `server`: `None` where
    /// the call belongs to no run and chose nothing, whose newest is used.
    pub(super) async fn chosen_for_own_server(
        &self,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        user_id: &str,
        server: &str,
    ) -> Result<Option<crate::domain::credential::CredentialBindingId>, SealSessionError> {
        let required = || {
            binding_required(
                crate::domain::own_mcp::binding_required_sentence(server),
                None,
            )
        };
        match acting.contexts.server(server) {
            ServerChoice::NotGiven if !acting.has_execution_record => Ok(None),
            // Zaru ADR-0071 D1: a run that named nothing for the server
            // reaches none of its person's bindings.
            ServerChoice::NotGiven => Err(binding_required_needing(
                crate::application::credential_service::no_profile_names_sentence(
                    self.server_display_name(server),
                ),
                crate::domain::seal_session::RefusalNeeds::profile(None),
            )),
            ServerChoice::None => Err(required()),
            ServerChoice::Bindings(chosen) => {
                match self
                    .pick_binding(tenant_id, user_id, server, &chosen, None)
                    .await?
                {
                    ContextChoice::Binding(id) => Ok(Some(id)),
                    _ => Err(required()),
                }
            }
        }
    }

    /// `tool` of a provider registration's `server` (AEGIS ADR-157, Update of
    /// 2026-12-07 P1), with the binding the run or the conversation chose for
    /// it: a workspace's own server by the address and the headers its
    /// binding holds (ADR-137), as an agent's call reaches it, and a platform
    /// server of the gateway by its name. `confirmed` is the own server the
    /// person's yes to a read was compared with: the record this call is made
    /// from must still be that one, else nothing is sent.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn call_provider_tool(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        server: &str,
        tool: &str,
        args: serde_json::Value,
        confirmed: Option<&crate::domain::provider_read_confirmation::OwnServer>,
    ) -> Result<serde_json::Value, SealSessionError> {
        let changed = || {
            SealSessionError::InternalError(format!(
                "the server '{server}' or its credential changed just now, so nothing was sent; plan again"
            ))
        };
        let tool_name = format!("{server}.{tool}");
        if self.own_server_family(&tool_name).is_none() {
            if confirmed.is_some() {
                return Err(changed());
            }
            return self
                .invoke_remote_tool_with_binding_for_run(run, tenant_id, acting, server, tool, args)
                .await;
        }
        let required = || {
            binding_required(
                crate::domain::own_mcp::binding_required_sentence(server),
                None,
            )
        };
        let Some((user_id, source)) = acting
            .user_id
            .as_deref()
            .zip(self.tool_credentials.as_ref())
        else {
            return Err(required());
        };
        let chosen = self
            .chosen_for_own_server(tenant_id, acting, user_id, server)
            .await?;
        let handover = source
            .own_mcp_handover(tenant_id, user_id, server, chosen)
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!(
                    "resolving the server '{server}' failed: {e}"
                ))
            })?
            .ok_or_else(required)?;
        if let Some(confirmed) = confirmed {
            // Read again now that the secret was read: a replacement is on
            // the record before the new secret is stored.
            let now = source
                .own_mcp_server(tenant_id, user_id, server, Some(handover.binding_id))
                .await
                .map_err(|e| {
                    SealSessionError::InternalError(format!(
                        "reading the server '{server}' failed: {e}"
                    ))
                })?;
            if *confirmed != handover.stored || now.as_ref() != Some(confirmed) {
                return Err(changed());
            }
        }
        self.invoke_own_mcp(
            crate::domain::execution::ExecutionId(run),
            tenant_id,
            acting,
            &tool_name,
            args,
            &handover,
        )
        .await
    }
}

/// `contexts` as the choice map a conversation's listing reads: each server
/// with the binding ids the dispatch named.
fn contexts_as_choices(
    contexts: &crate::domain::execution::ExecutionContexts,
) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    for (server, choice) in contexts.servers() {
        let ServerChoice::Bindings(ids) = choice else {
            continue;
        };
        map.insert(
            server.to_string(),
            Value::Array(
                ids.iter()
                    .map(|id| Value::String(id.0.to_string()))
                    .collect(),
            ),
        );
    }
    map
}

/// The binding ids in one context choice: one string, or a list of strings.
fn chosen_binding_ids(choice: &Value) -> Vec<crate::domain::credential::CredentialBindingId> {
    let texts: Vec<&str> = match choice {
        Value::String(text) => vec![text.as_str()],
        Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
        _ => return Vec::new(),
    };
    texts
        .into_iter()
        .filter_map(|text| {
            uuid::Uuid::parse_str(text)
                .ok()
                .map(crate::domain::credential::CredentialBindingId)
        })
        .collect()
}

/// A profile reads a person's own servers as a call does (ADR-137 R9,
/// ADR-158 Update of 2026-12-11): a binding is an own server when it is a
/// secret with a server address whose family no builtin, registered or
/// node-wide server holds, admitted when its context declares
/// `own_servers`; its tools are those a conversation would be listed, with
/// the last good listing standing in for a server that cannot be listed.
#[async_trait::async_trait]
impl crate::application::profile_service::ProfileOwnServers for ToolInvocationService {
    fn admitted_own_family(
        &self,
        context: &str,
        binding: &crate::domain::credential::UserCredentialBinding,
    ) -> Option<String> {
        if binding.credential_type != crate::domain::credential::CredentialType::Secret
            || binding.metadata.service_url.is_none()
            || !self.admits_own_servers(context)
        {
            return None;
        }
        let family = binding.provider.as_str();
        self.own_server_family(&format!("{family}.tool"))
            .map(str::to_string)
    }

    fn connection_families(&self) -> Vec<String> {
        use crate::application::profile_service::{CALENDAR_FAMILY, MAIL_FAMILY};
        [MAIL_FAMILY, CALENDAR_FAMILY]
            .into_iter()
            .map(str::to_string)
            .chain(self.remote_tool_servers.iter().cloned())
            .collect()
    }

    async fn own_server_tools(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        context: &crate::domain::security_context::SecurityContext,
        binding: &crate::domain::credential::UserCredentialBinding,
    ) -> Result<Vec<(String, String)>, String> {
        let family = binding.provider.as_str().to_string();
        let mut choices = serde_json::Map::new();
        choices.insert(family, serde_json::json!([binding.id.0.to_string()]));
        let listing = self
            .listed_own_mcp_tools(tenant, Some(user_sub), context, &choices, None)
            .await;
        if let Some(unlisted) = listing.unlisted.first() {
            return Err(unlisted.message.clone());
        }
        Ok(listing
            .tools
            .into_iter()
            .map(|tool| (tool.name, tool.description))
            .collect())
    }
}

#[async_trait::async_trait]
impl crate::domain::own_mcp::OwnMcpListing for ToolInvocationService {
    async fn list_own_server(
        &self,
        request: &crate::domain::own_mcp::OwnMcpListRequest,
    ) -> Result<Vec<crate::domain::own_mcp::OwnMcpTool>, crate::domain::own_mcp::OwnMcpListFailure>
    {
        use crate::domain::own_mcp::{OwnMcpListFailure, OwnMcpTool};
        use crate::infrastructure::seal_gateway_proto::{BoundServer, Header, ListToolsRequest};
        if !self.gateway_channel_is_confidential() {
            return Err(OwnMcpListFailure::Unreachable);
        }
        let acting = GatewayActing {
            user_id: None,
            agent_id: crate::domain::agent::AgentId::new(),
            workflow_id: None,
            contexts: Default::default(),
            has_execution_record: false,
            app: None,
        };
        let bound = BoundServer {
            server: request.server.clone(),
            credential: None,
            server_url: request.server_url.clone(),
            credential_headers: request
                .headers
                .iter()
                .map(|(name, value)| Header {
                    name: name.clone(),
                    value: value.clone(),
                })
                .collect(),
        };
        let listing = ListToolsRequest {
            tenant_id: String::new(),
            acting: Some(acting.to_proto()),
            bound_servers: vec![bound],
            policy: None,
        };
        match self
            .list_gateway_tools(listing, GATEWAY_LIST_TOOLS_TIMEOUT)
            .await
        {
            Ok(tools) => Ok(tools
                .into_iter()
                .map(|tool| OwnMcpTool {
                    name: tool.name,
                    description: tool.description,
                })
                .collect()),
            // AEGIS ADR-137 R6, R7: the gateway's refusal is the vault's to
            // show by its code and sentence; only a gateway the platform
            // did not reach is "unreachable".
            Err(e) => match listing_refusal(&e) {
                Some(refusal) => Err(OwnMcpListFailure::Refused {
                    code: refusal.code,
                    text: refusal.message,
                }),
                None => {
                    tracing::warn!(server = %request.server, error = %e, "an own server's listing did not reach the gateway");
                    Err(OwnMcpListFailure::Unreachable)
                }
            },
        }
    }
}

/// The grounding payload in a `tools/call` result: its first content item's
/// text, parsed as JSON (`null` when there is none). A result marked
/// `isError` is the server's refusal, `REMOTE_TOOL_ERROR`, with its text.
fn grounding_payload(result: &serde_json::Value) -> Result<serde_json::Value, GroundingRefusal> {
    let text = result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .and_then(|content| content.first())
        .and_then(|item| item.get("text"))
        .and_then(serde_json::Value::as_str);
    if result.get("isError").and_then(serde_json::Value::as_bool) == Some(true) {
        return Err(GroundingRefusal::Refused {
            code: "REMOTE_TOOL_ERROR".to_string(),
            message: text.unwrap_or("The server refused the call.").to_string(),
        });
    }
    Ok(text
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(serde_json::Value::Null))
}

#[async_trait::async_trait]
impl RemoteServerGrounding for ToolInvocationService {
    async fn ground_token(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
        server: &str,
        tool: &str,
        token: &SensitiveString,
    ) -> Result<serde_json::Value, GroundingRefusal> {
        self.ground_remote_token(tenant_id, user_id, server, tool, token)
            .await
    }
}

#[cfg(test)]
#[path = "gateway_wire_tests.rs"]
mod gateway_wire_tests;

/// The checks a tool call's envelope passes before its context is evaluated
/// (`SealSession::evaluate_call`'s first four), for the context-tools
/// listing (AEGIS ADR-132 S8), whose `tools/list` names no tool for a
/// security context to evaluate: the session is active and unexpired, the
/// envelope carries its token, the signature verifies, and the payload is a
/// `tools/list` request.
fn verify_listing_envelope(
    session: &mut crate::domain::seal_session::SealSession,
    envelope: &(impl EnvelopeVerifier + ?Sized),
) -> Result<(), SealSessionError> {
    use crate::domain::seal_session::SessionStatus;
    if session.status != SessionStatus::Active {
        return Err(SealSessionError::SessionInactive(session.status.clone()));
    }
    if chrono::Utc::now() > session.expires_at {
        session.status = SessionStatus::Expired;
        return Err(SealSessionError::SessionExpired);
    }
    if envelope.security_token() != &session.security_token_raw {
        return Err(SealSessionError::SignatureVerificationFailed(
            "security token does not match the active SEAL session".to_string(),
        ));
    }
    envelope.verify_signature(&session.agent_public_key)?;
    match envelope.extract_tool_name().as_deref() {
        Some("tools/list") => Ok(()),
        _ => Err(SealSessionError::MalformedPayload(
            "a context-tools listing is a 'tools/list' request".to_string(),
        )),
    }
}

/// Which tools a run's chosen bindings of one key name, and how
/// ([`ToolInvocationService::name_chosen_bindings`]).
struct ChosenNames {
    /// The choice key (`imap`, `caldav`).
    key: &'static str,
    /// The argument rewritten to the names' `enum`.
    property: &'static str,
    /// The description's opening, before the names.
    described: &'static str,
    /// Whether a tool is one of the key's.
    of_tool: fn(&str) -> bool,
}
