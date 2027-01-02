use super::*;

use crate::domain::execution::{attachments_named_apart, AttachmentRef};

/// The mark a workflow's `input_schema` sets on an input that names one of
/// the run's attached files (AEGIS ADR-143 S7b): `x-aegis-attachment-name:
/// true` on the input's property. An extension keyword, so the schema's
/// validation ignores it.
pub(super) const ATTACHMENT_NAME_MARK: &str = "x-aegis-attachment-name";

/// Fill and check each input `input_schema` marks as naming an attached
/// file, before the run starts (AEGIS ADR-143 S7a, S7b). Left out with
/// exactly one attachment, the input is that attachment's name; left out
/// with several, or naming no attached file, the run is refused with the
/// sentence returned. A run carrying no attachment is left to the step's
/// own refusal (S4), and an input of another type to the schema's.
fn fill_attachment_names(
    input_schema: Option<&Value>,
    input: &mut Value,
    attachments: &[AttachmentRef],
) -> Result<(), String> {
    let Some(properties) = input_schema
        .and_then(|schema| schema.get("properties"))
        .and_then(Value::as_object)
    else {
        return Ok(());
    };
    if attachments.is_empty() {
        return Ok(());
    }
    let names: Vec<&str> = attachments.iter().map(|a| a.name.as_str()).collect();
    let listed = names.join(", ");
    for (key, property) in properties {
        if property.get(ATTACHMENT_NAME_MARK) != Some(&Value::Bool(true)) {
            continue;
        }
        match input.get(key) {
            Some(Value::String(named)) => {
                if !names.contains(&named.as_str()) {
                    return Err(format!(
                        "No attached file is named '{named}'; the attached files are: {listed}."
                    ));
                }
            }
            None | Some(Value::Null) => {
                if names.len() > 1 {
                    return Err(format!(
                        "This run reads one recording and several files are attached ({listed}); name the one to transcribe in {key}."
                    ));
                }
                if let Some(obj) = input.as_object_mut() {
                    obj.insert(key.clone(), Value::String(names[0].to_string()));
                }
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// An agent's registration of a manifest declaring `unattended`, answered
/// when its card is raised.
const CONSENT_CARD_RAISED: &str = "This workflow runs calls unattended, so registering it needs its person's consent: a card is waiting for them, and approving it registers this manifest.";

/// The same answer for a manifest that declares no `unattended` and has a
/// step given a secret and open to any public host.
const WARNING_CARD_RAISED: &str = "This workflow gives a secret to a step that may reach any host, so registering it needs its person's word: a card is waiting for them, and approving it registers this manifest.";

/// An agent's registration of a manifest that needs a person's consent on a
/// node with no approval gate to raise its card on.
const NO_CONSENT_CARD: &str = "this node has no approval gate to ask the person on, so a manifest that declares approval: unattended, or gives a secret to a step that may reach any host, is registered with aegis workflow deploy or the REST API";

impl ToolInvocationService {
    /// What the answers of the tools that check or register `workflow` warn
    /// of, refusing nothing for it: a call of Carbon Forge in a workflow that
    /// shows no tree ([`crate::domain::execution_token::no_tree_warning`]).
    fn workflow_warnings(&self, workflow: &Workflow) -> Vec<String> {
        crate::domain::execution_token::no_tree_warning(workflow, self.run_tree_server())
            .into_iter()
            .collect()
    }

    /// An agent's registration of a manifest that declares `approval:
    /// unattended` registers nothing by itself (AEGIS ADR-164, Update of
    /// 2026-12-16, item 3): it raises a card to the person, carrying the
    /// workflow, its version, what it runs unattended, each warning and the
    /// manifest's digest. Approving the card registers that manifest. The
    /// answer is the tool's result body. A manifest with a warning to
    /// acknowledge raises the same card (AEGIS ADR-169, Update of 2026-12-24,
    /// item 7). `None` for a manifest with neither, which registers as before.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn registration_consent_card(
        &self,
        tool: &str,
        workflow: &crate::domain::workflow::Workflow,
        manifest_yaml: &str,
        force: bool,
        tenant_id: &TenantId,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        // The person the card asks: the caller, or a create run's person.
        user_sub: Option<&str>,
        security_context_name: &str,
        conversation: Option<&str>,
    ) -> Option<Value> {
        use crate::application::tool_approval_service::{GateOutcome, GatedCall};
        use crate::domain::tool_approval::{ApprovalContract, REGISTRATION_CONSENT_TOOL};
        use sha2::{Digest, Sha256};

        let unattended = workflow.declares_unattended();
        let warnings: Vec<String> = workflow
            .registration_warnings()
            .into_iter()
            .map(|warning| warning.sentence)
            .collect();
        if !unattended && warnings.is_empty() {
            return None;
        }
        let refused = |error: String| {
            Some(serde_json::json!({
                "tool": tool,
                "deployed": false,
                "updated": false,
                "error": error,
            }))
        };
        let Some(approvals) = self.tool_approval_service.as_ref() else {
            return refused(NO_CONSENT_CARD.to_string());
        };
        let arguments = serde_json::json!({
            "workflow": workflow.metadata.name,
            "version": workflow.metadata.version.clone().unwrap_or_default(),
            "unattended": workflow.unattended_declarations(),
            "warnings": warnings,
            "manifest_sha256": hex::encode(Sha256::digest(manifest_yaml.as_bytes())),
            "manifest_yaml": manifest_yaml,
            "force": force,
        });
        let outcome = approvals
            .gate(GatedCall {
                // The registration is its approver's own, not the key's.
                key_scopes: None,
                tenant_id,
                user_sub,
                execution_id,
                agent_id,
                tool_name: REGISTRATION_CONSENT_TOOL,
                arguments: &arguments,
                security_context_name,
                conversation_id: conversation,
                profile_id: None,
                contexts: None,
                contract: ApprovalContract {
                    binding_argument: None,
                    version_argument: None,
                    approval_summary: Some(
                        [
                            "workflow",
                            "version",
                            "unattended",
                            "warnings",
                            "force",
                            "manifest_sha256",
                        ]
                        .map(str::to_string)
                        .to_vec(),
                    ),
                },
                profile_bounds: &[],
                run_approval: None,
                // A registration's consent card is the registering person's.
                workload: None,
            })
            .await;
        match outcome {
            Ok(GateOutcome::Pending { result }) => Some(serde_json::json!({
                "tool": tool,
                "deployed": false,
                "updated": false,
                "status": "approval_pending",
                "approval_id": result.get("approval_id").cloned().unwrap_or(Value::Null),
                "summary": result.get("summary").cloned().unwrap_or(Value::Null),
                "message": if unattended { CONSENT_CARD_RAISED } else { WARNING_CARD_RAISED },
            })),
            // No standing choice answers the card, so the gate always holds it.
            Ok(_) => refused(NO_CONSENT_CARD.to_string()),
            Err(e) => refused(e.to_string()),
        }
    }

    /// Register the manifest a person's approved consent card showed:
    /// exactly that manifest, by its digest, in the card's workspace, and,
    /// where it declares `unattended`, only on the approval of someone
    /// holding that workspace's authority.
    pub(super) async fn register_on_consent(
        &self,
        request: &crate::domain::tool_approval::ToolApprovalRequest,
    ) -> Result<Value, String> {
        use crate::domain::workflow::{RegistrationConsent, UNATTENDED_NEEDS_AUTHORITY};
        use sha2::{Digest, Sha256};

        let args = &request.arguments;
        let yaml = args
            .get("manifest_yaml")
            .and_then(Value::as_str)
            .ok_or("the card carries no manifest")?;
        if args.get("manifest_sha256").and_then(Value::as_str)
            != Some(hex::encode(Sha256::digest(yaml.as_bytes())).as_str())
        {
            return Err("the manifest is not the one the card showed".to_string());
        }
        let workflow = WorkflowParser::parse_yaml(yaml).map_err(|e| e.to_string())?;
        if workflow.declares_unattended()
            && !crate::application::registration_authority::holds_registration_authority(
                self.team_repo.as_deref(),
                self.membership_repo.as_deref(),
                &request.user_sub,
                &request.tenant_id,
            )
            .await
        {
            return Err(UNATTENDED_NEEDS_AUTHORITY.to_string());
        }
        let register = self
            .register_workflow_use_case
            .as_ref()
            .ok_or("Workflow registration use case not configured")?;
        let consent = RegistrationConsent {
            authority: true,
            acknowledged_warnings: workflow
                .registration_warnings()
                .into_iter()
                .map(|warning| warning.tool)
                .collect(),
        };
        let registered = register
            .register_workflow_for_tenant(
                &request.tenant_id,
                yaml,
                args.get("force").and_then(Value::as_bool).unwrap_or(false),
                crate::domain::workflow::WorkflowScope::Tenant,
                &consent,
            )
            .await
            .map_err(|e| e.to_string())?;
        Ok(serde_json::json!({
            "registered": {
                "workflow_id": registered.workflow_id,
                "name": registered.name,
                "version": registered.version,
                "status": registered.status,
                "warnings": self.workflow_warnings(&workflow),
            }
        }))
    }

    /// The requester of `aegis.workflow.promote` and `demote`, from the
    /// identity the dispatch was authenticated as and nothing the call
    /// supplies (AEGIS security-audits/020): whether it may change a scope
    /// comes from `scope` ([`crate::domain::iam::TenantScope::changes_scope`]:
    /// `aegis:operator` or `aegis:admin`, AEGIS DEC-97 c4), and
    /// its user from the caller's `sub`, else the security context's name.
    /// The tools once read `roles` and `user_id` from their arguments, so a
    /// caller that passed `"roles": ["aegis:operator"]` promoted to global.
    pub(super) fn resolve_scope_change_requester(
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        security_context: &crate::domain::security_context::SecurityContext,
        tenant_id: &TenantId,
        scope: &crate::domain::iam::TenantScope,
    ) -> crate::application::workflow_scope::ScopeChangeRequester {
        crate::application::workflow_scope::ScopeChangeRequester {
            user_id: caller_identity
                .map(|identity| identity.sub.clone())
                .unwrap_or_else(|| security_context.name.clone()),
            tenant_id: tenant_id.clone(),
            operator: scope.changes_scope(),
        }
    }

    /// The scope service the MCP tools change a scope through, recording
    /// each change in the global-scope audit sink when one is configured.
    fn workflow_scope_service(
        &self,
        repo: &Arc<dyn crate::domain::repository::WorkflowRepository>,
    ) -> crate::application::workflow_scope::WorkflowScopeService {
        let service = crate::application::workflow_scope::WorkflowScopeService::new(
            repo.clone(),
            self.event_bus.clone(),
        );
        match &self.global_scope_audit {
            Some(sink) => service.with_audit(sink.clone()),
            None => service,
        }
    }

    pub(super) async fn invoke_aegis_workflow_validate_tool(
        &self,
        args: &Value,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let manifest_yaml = args
            .get("manifest_yaml")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.validate requires 'manifest_yaml' string".to_string(),
                )
            })?;

        let workflow = match WorkflowParser::parse_yaml(manifest_yaml) {
            Ok(workflow) => workflow,
            Err(error) => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.validate",
                    "valid": false,
                    "deterministic_validation": {
                        "passed": false,
                        "error": format!("Workflow parser validation failed: {error}"),
                    },
                })));
            }
        };

        if let Err(error) = WorkflowValidator::check_for_cycles(&workflow) {
            return Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.validate",
                "valid": false,
                "deterministic_validation": {
                    "passed": false,
                    "error": format!("Workflow cycle validation failed: {error}"),
                },
            })));
        }

        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "tool": "aegis.workflow.validate",
            "valid": true,
            "deterministic_validation": { "passed": true },
            "warnings": self.workflow_warnings(&workflow),
            "workflow": {
                "workflow_id": workflow.id.to_string(),
                "name": workflow.metadata.name,
                "version": workflow.metadata.version.clone().unwrap_or_default(),
                "state_count": workflow.spec.states.len(),
                "initial_state": workflow.spec.initial_state.as_str(),
            },
        })))
    }

    pub(super) async fn invoke_aegis_workflow_run_tool(
        &self,
        args: &mut Value,
        _security_context: &crate::domain::security_context::SecurityContext,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        // Zaru ADR-0028 W49b (3): the goal this run is started for, checked
        // before anything starts, as `aegis.workflow.generate` checks its own.
        let goal_id = match self
            .goal_for_start("aegis.workflow.run", args, caller_identity, _scope)
            .await?
        {
            Ok(goal_id) => goal_id,
            Err(refused) => return Ok(goal_refusal(refused)),
        };
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.run requires 'name' string".to_string(),
                )
            })?
            .to_string();
        let version = args
            .get("version")
            .and_then(|v| v.as_str())
            .map(String::from);

        // AEGIS ADR-173, Update of 2026-12-20: an inline spec (U1) and an
        // idempotency key (U3), checked before anything is held, registered
        // or started.
        let dispatch = match RunDispatch::of(args, &name, version.as_deref()) {
            Ok(dispatch) => dispatch,
            Err(sentence) => return Ok(run_refusal("invalid_run", sentence)),
        };
        if dispatch.needs_inline_specs() && self.inline_specs.is_none() {
            return Ok(run_refusal(
                "invalid_run",
                "This node takes no inline spec or idempotency key on aegis.workflow.run."
                    .to_string(),
            ));
        }
        let key = dispatch.key.as_ref().map(|(source, key)| {
            crate::application::stimulus_router::ReceiptKey {
                tenant_id: tenant_id.clone(),
                source: source.clone(),
                idempotency_key: key.clone(),
            }
        });
        let workflows = self.start_workflow_execution_use_case.as_deref();
        let mut hold = None;
        if let (Some(key), Some(inline)) = (key, &self.inline_specs) {
            use crate::application::stimulus_router::{claim, Claim};
            match claim(&inline.receipts, workflows, key).await {
                Ok(Claim::Held(held)) => hold = Some(held),
                Ok(Claim::Answered {
                    execution,
                    workflow,
                    ..
                }) => {
                    return Ok(ToolInvocationResult::Direct(
                        self.run_answer(&execution, workflow.as_deref()),
                    ));
                }
                Ok(Claim::InFlight(run)) => {
                    return Ok(ToolInvocationResult::Direct(self.in_flight_answer(run)));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "the receipts of aegis.workflow.run's keys could not be read");
                    return Ok(run_refusal(
                        "receipts_unavailable",
                        "The run was not started: its idempotency key could not be checked. Call again."
                            .to_string(),
                    ));
                }
            }
        }

        let starting = self.start_run(
            args,
            &tenant_id,
            goal_id,
            &dispatch,
            caller_identity,
            _scope,
            hold.as_ref(),
        );
        let run = match &hold {
            Some(hold) => hold.renewing(starting).await,
            None => starting.await,
        };
        if let Some(hold) = &hold {
            use crate::application::stimulus_router::FailedStart;
            // A started run completes its key; a call that started nothing
            // lets it go (U3).
            match &run {
                Ok((_, Some((execution, workflow)))) => hold.complete(execution, workflow).await,
                _ => match hold.fail(workflows).await {
                    FailedStart::Started {
                        execution,
                        workflow,
                    } => {
                        tracing::warn!(execution, "a start failed after its run started");
                        return Ok(ToolInvocationResult::Direct(
                            self.run_answer(&execution, Some(&workflow)),
                        ));
                    }
                    FailedStart::NotStarted => {}
                    FailedStart::Unknown(execution) => {
                        tracing::warn!(execution = %execution.0, "a start failed and its run may be there");
                        return Ok(ToolInvocationResult::Direct(
                            self.in_flight_answer(Some(execution)),
                        ));
                    }
                },
            }
        }
        let (answer, _) = run?;
        Ok(ToolInvocationResult::Direct(answer))
    }

    /// `aegis.workflow.run`'s answer for a started run: its execution, the
    /// version it started, and its page where Zaru's web origin is known
    /// (ADR-173 U4).
    fn run_answer(&self, execution_id: &str, workflow: Option<&str>) -> Value {
        let mut answer = serde_json::json!({
            "tool": "aegis.workflow.run",
            "status": "started",
        });
        if let Some(workflow) = workflow {
            answer["workflow"] = Value::from(workflow);
        }
        self.name_run(&mut answer, execution_id);
        answer
    }

    /// `aegis.workflow.run`'s answer while its key is still starting `run`,
    /// or the engine cannot yet speak for it.
    fn in_flight_answer(&self, run: Option<crate::domain::execution::ExecutionId>) -> Value {
        let mut answer = refusal_answer(
            "in_flight",
            "A run with this idempotency key is still starting. Call again in a moment."
                .to_string(),
        );
        if let Some(run) = run {
            self.name_run(&mut answer, &run.0.to_string());
        }
        answer
    }

    /// Name the run `execution_id` in `answer`, with its page where Zaru's
    /// web origin is known.
    fn name_run(&self, answer: &mut Value, execution_id: &str) {
        answer["execution_id"] = Value::from(execution_id);
        if let Some(origin) = self
            .inline_specs
            .as_ref()
            .and_then(|inline| inline.web_origin.as_deref())
        {
            answer["html_url"] = Value::from(crate::application::stimulus_router::run_page(
                origin,
                execution_id,
            ));
        }
    }

    /// Registers the run's inline spec, if it carries one, and starts the
    /// run, under `hold`'s key when it has one: the answer, and the
    /// execution and version it started.
    #[allow(clippy::too_many_arguments)]
    async fn start_run(
        &self,
        args: &mut Value,
        tenant_id: &TenantId,
        goal_id: Option<crate::domain::goal::GoalId>,
        dispatch: &RunDispatch,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
        hold: Option<&crate::application::stimulus_router::StartHold>,
    ) -> Result<(Value, Option<(String, String)>), SealSessionError> {
        let refused = |code: &str, sentence: String| Ok((refusal_answer(code, sentence), None));
        // U1, U2: the spec is registered for the caller, a workload's
        // session's workload included, and the run starts it by its id.
        let (name, version, shown) = match (&dispatch.inline, &self.inline_specs) {
            (Some((spec, name, version)), Some(inline)) => {
                let Some(caller) = caller_identity else {
                    return refused(
                        "invalid_run",
                        "An inline spec is registered for its caller; this call names none."
                            .to_string(),
                    );
                };
                match inline
                    .ephemeral
                    .register_ephemeral(tenant_id, caller, spec, name, version)
                    .await
                {
                    Ok(registered) => {
                        let shown = format!("{}@{}", registered.name, registered.version);
                        if let Some(hold) = hold {
                            hold.call(&shown);
                        }
                        (registered.workflow_id, None, Some(shown))
                    }
                    Err(refusal) => {
                        let (code, sentence) = refusal.code_and_sentence();
                        return refused(code, sentence);
                    }
                }
            }
            _ => (dispatch.name.clone(), dispatch.version.clone(), None),
        };
        let name = name.as_str();

        let mut input = args.get("input").cloned().unwrap_or(serde_json::json!({}));
        // DEC-117 clause 10: the machine the start names for the whole run.
        if let Some(edge) = args.get("edge") {
            if let Err(sentence) = crate::domain::runner_choice::name_machine(edge, &mut input) {
                return refused("invalid_run", sentence);
            }
        }
        // Zaru ADR-0055 D14: the dispatch's binding choices ride in the
        // input's reserved key `contexts`.
        super::context_args::carry_contexts(args, &mut input)?;
        super::repository_args::carry_repositories(args, &mut input)?;
        // AEGIS ADR-126, Update of 2026-10-07 (2), clauses 3 and 3a: the
        // conversation the run was started from, only as the facade wrote it.
        super::context_args::carry_conversation(args, &mut input);
        super::context_args::carry_started_from(args, &mut input);
        // AEGIS ADR-143 S3: the attachments ride in the run's
        // `input.attachments`, as `aegis.execute.intent` places them, each
        // under the name its steps find it at (S4a).
        let attachments = attachments_named_apart(super::attachment_args::parse_attachments(args)?);
        if !attachments.is_empty() {
            let attachments_json = serde_json::to_value(&attachments).map_err(|e| {
                SealSessionError::InternalError(format!(
                    "Failed to serialize attachments for workflow run: {e}"
                ))
            })?;
            match input.as_object_mut() {
                Some(obj) => {
                    obj.insert("attachments".to_string(), attachments_json);
                }
                None => {
                    let original = std::mem::replace(&mut input, serde_json::Value::Null);
                    let mut wrapper = serde_json::Map::new();
                    wrapper.insert("value".to_string(), original);
                    wrapper.insert("attachments".to_string(), attachments_json);
                    input = serde_json::Value::Object(wrapper);
                }
            }
        }
        let blackboard = args.get("blackboard").cloned();
        let intent = args
            .get("intent")
            .and_then(|v| v.as_str())
            .map(String::from);

        // AEGIS ADR-143 S7a, S7b: an input naming an attached file is
        // filled from the run's only attachment, or the run is refused here,
        // before any execution or container exists.
        if let Some(workflow) = self
            .workflow_for_run(tenant_id, name, version.as_deref())
            .await
        {
            if let Err(sentence) = fill_attachment_names(
                workflow.metadata.input_schema.as_ref(),
                &mut input,
                &attachments,
            ) {
                return refused("invalid_run", sentence);
            }
        }

        let start_use_case = match &self.start_workflow_execution_use_case {
            Some(uc) => uc,
            None => {
                return refused(
                    "not_configured",
                    "Workflow execution service not configured".to_string(),
                );
            }
        };

        let request = crate::application::start_workflow_execution::StartWorkflowExecutionRequest {
            key_scopes: _scope.key_scopes.clone(),
            // AEGIS ADR-164 W9: a run a workload starts records it.
            workload_initiator: _scope.workload.clone(),
            seal_attestation: _scope.seal_attestation.clone(),
            workflow_id: name.to_string(),
            input,
            blackboard,
            version,
            tenant_id: Some(tenant_id.clone()),
            security_context_name: Some("aegis-system-agent-runtime".to_string()),
            intent,
        };
        let started = match hold {
            Some(hold) => {
                start_use_case
                    .start_held_for_tenant(tenant_id, request, caller_identity, hold)
                    .await
            }
            None => {
                start_use_case
                    .start_execution_for_tenant(tenant_id, request, caller_identity)
                    .await
            }
        };
        match started {
            Ok(started) => {
                // An ephemeral version is named by the dispatch's name; a
                // registered one by the version the start resolved (U4).
                let workflow = shown.unwrap_or(started.workflow);
                let kept = Some((started.execution_id.clone(), workflow.clone()));
                // Bound to its goal, so the goal's cancel reaches the run and
                // the goal's rounds see it.
                if let Some(closed) = self
                    .bind_to_goal(
                        goal_id,
                        &started.execution_id,
                        crate::domain::goal::BoundKind::Workflow,
                    )
                    .await
                {
                    return Ok((closed, kept));
                }
                Ok((
                    self.run_answer(&started.execution_id, Some(&workflow)),
                    kept,
                ))
            }
            Err(e) => {
                let sentence = format!("Failed to start workflow: {e}");
                // ADR-072 section 9: the refusal carries its limit and when
                // its window closes.
                let mut answer = super::start_refusals::start_refused(
                    "aegis.workflow.run",
                    sentence.clone(),
                    &e,
                );
                let passes = answer
                    .get("code")
                    .and_then(Value::as_str)
                    .map(crate::application::stimulus_router::retryable);
                match passes {
                    Some(passes) => {
                        answer["retryable"] = Value::from(passes);
                        Ok((answer, None))
                    }
                    None => refused(
                        crate::application::stimulus_router::start_failure_code(
                            &e,
                            // A key's run was asked for before this is
                            // answered: one that may be there is in flight.
                            hold.is_some(),
                        ),
                        sentence,
                    ),
                }
            }
        }
    }

    /// The workflow `aegis.workflow.run` would start, resolved as the start
    /// resolves it: by id, by name and version, or by name. `None` when no
    /// repository is configured or none is found; the start then answers
    /// for itself.
    pub(super) async fn workflow_for_run(
        &self,
        tenant_id: &TenantId,
        name: &str,
        version: Option<&str>,
    ) -> Option<Workflow> {
        let repo = self.workflow_repository.as_ref()?;
        let found = if let Ok(uuid) = uuid::Uuid::parse_str(name) {
            repo.find_by_id_for_tenant(
                tenant_id,
                crate::domain::workflow::WorkflowId::from_uuid(uuid),
            )
            .await
        } else if let Some(version) = version {
            repo.resolve_by_name_and_version(tenant_id, name, version)
                .await
        } else {
            repo.resolve_by_name(tenant_id, name).await
        };
        match found {
            Ok(workflow) => workflow,
            Err(e) => {
                tracing::warn!(workflow = name, error = %e, "The workflow to run could not be read before its start");
                None
            }
        }
    }

    pub(super) async fn invoke_aegis_workflow_execution_list_tool(
        &self,
        args: &mut Value,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let limit: usize = args
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).min(200))
            .unwrap_or(20);
        let offset: usize = args
            .get("offset")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(0);

        let repo = match &self.workflow_execution_repo {
            Some(repo) => repo,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.executions.list",
                    "error": "Workflow execution repository not configured"
                })));
            }
        };

        let active = args.get("active").and_then(Value::as_bool) == Some(true);
        let asked = if let Some(workflow_ref) = args.get("workflow_id").and_then(|v| v.as_str()) {
            let workflow_id = if let Ok(uuid) = uuid::Uuid::parse_str(workflow_ref) {
                crate::domain::workflow::WorkflowId(uuid)
            } else if let Some(workflow_repo) = &self.workflow_repository {
                match workflow_repo
                    .resolve_by_name(&tenant_id, workflow_ref)
                    .await
                {
                    Ok(Some(workflow)) => workflow.id,
                    Ok(None) => {
                        return Ok(ToolInvocationResult::Direct(serde_json::json!({
                            "tool": "aegis.workflow.executions.list",
                            "error": format!("Workflow '{workflow_ref}' not found")
                        })));
                    }
                    Err(error) => {
                        return Ok(ToolInvocationResult::Direct(serde_json::json!({
                            "tool": "aegis.workflow.executions.list",
                            "error": format!("Failed to resolve workflow '{workflow_ref}': {error}")
                        })));
                    }
                }
            } else {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.executions.list",
                    "error": format!("workflow_id '{workflow_ref}' is not a UUID and workflow repository is not configured")
                })));
            };

            Some(workflow_id)
        } else {
            None
        };
        use crate::domain::repository::{ListPage, WorkflowRunsOf};
        let of = match asked {
            workflow if active => WorkflowRunsOf::Active {
                tenant: Some(tenant_id),
                workflow,
            },
            Some(workflow_id) => WorkflowRunsOf::Workflow(tenant_id, workflow_id),
            None => WorkflowRunsOf::Tenant(tenant_id),
        };

        // One row more than the page says whether another page follows.
        match repo.list_rows(&of, true, limit + 1, offset).await {
            Ok(rows) => {
                let page = ListPage::of(rows, limit, offset);
                let items: Vec<Value> = page
                    .rows
                    .into_iter()
                    .map(|execution| {
                        serde_json::json!({
                            "execution_id": execution.id.to_string(),
                            "workflow_id": execution.workflow_id.to_string(),
                            "status": format!("{:?}", execution.status).to_lowercase(),
                            "current_state": execution.current_state.as_str(),
                            "running_states": execution.running_states.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                            "edge_id": execution.edge_id,
                            "started_at": execution.started_at,
                            "last_transition_at": execution.last_transition_at,
                            "started_by": execution.started_by,
                            "origin": execution.origin,
                            "summary": super::summary::summarize_intent(&execution.intent_start),
                        })
                    })
                    .collect();

                Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.executions.list",
                    "count": items.len(),
                    "executions": items,
                    "limit": limit,
                    "offset": offset,
                    "next_offset": page.next_offset,
                })))
            }
            Err(error) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.executions.list",
                "error": format!("Failed to list workflow executions: {error}")
            }))),
        }
    }

    pub(super) async fn invoke_aegis_workflow_execution_get_tool(
        &self,
        args: &mut Value,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let execution_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.executions.get requires 'execution_id' string".to_string(),
                )
            })?;
        let execution_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(execution_id_str).map_err(|error| {
                SealSessionError::InvalidArguments(format!(
                    "aegis.workflow.executions.get: invalid execution_id UUID: {error}"
                ))
            })?,
        );

        let repo = match &self.workflow_execution_repo {
            Some(repo) => repo,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.executions.get",
                    "error": "Workflow execution repository not configured"
                })));
            }
        };

        match repo.find_by_id_for_tenant(&tenant_id, execution_id).await {
            Ok(Some(execution)) => {
                let mut answer = serde_json::json!({
                    "tool": "aegis.workflow.executions.get",
                    "execution": {
                        "execution_id": execution.id.to_string(),
                        "workflow_id": execution.workflow_id.to_string(),
                        "status": format!("{:?}", execution.status).to_lowercase(),
                        "current_state": execution.current_state.as_str(),
                        "running_states": execution.running_states.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                        "waiting_for_room": self.waiting_for_room(&tenant_id, execution_id.0).await,
                        "waiting_for_runner": self.waiting_for_runner(&tenant_id, execution_id.0).await,
                        "edge_id": execution.edge_id,
                        "hosted_instead": crate::application::edge::run_placement::hosted_instead(&execution.input),
                        "input": execution.input,
                        "blackboard": execution.blackboard.data(),
                        "state_outputs": execution.state_outputs,
                        "started_at": execution.started_at,
                        "last_transition_at": execution.last_transition_at,
                        "started_by": execution.started_by(),
                    }
                });
                // The run's own, under `execution`: an `error` beside it is
                // this call's refusal (zaru ITEM-737).
                if let Some(reason) = failure_reason(repo.as_ref(), &execution).await {
                    answer["execution"]["error"] = Value::String(reason);
                }
                Ok(ToolInvocationResult::Direct(answer))
            }
            Ok(None) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.executions.get",
                "error": format!("Workflow execution '{execution_id_str}' not found")
            }))),
            Err(error) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.executions.get",
                "error": format!("Failed to fetch workflow execution: {error}")
            }))),
        }
    }

    pub(super) async fn invoke_aegis_workflow_status_tool(
        &self,
        args: &mut Value,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        const TOOL: &str = "aegis.workflow.status";
        match args.get("view").and_then(Value::as_str) {
            None => {}
            Some("steps") => {
                let tenant_id = Self::enforce_tenant_arg(args, scope)?;
                let run = uuid_argument(args, TOOL, "execution_id")?;
                let answer = match &self.run_steps {
                    Some(reader) => reader
                        .steps(&tenant_id, crate::domain::execution::ExecutionId(run))
                        .await
                        .map(|steps| steps.ok_or("Workflow execution not found")),
                    None => Ok(Err("This node keeps no steps of a run")),
                };
                return Ok(read_answer(TOOL, answer));
            }
            Some(other) => {
                return Err(SealSessionError::InvalidArguments(format!(
                    "aegis.workflow.status: unknown view '{other}'; the one there is is 'steps'"
                )))
            }
        }
        let result = self
            .invoke_aegis_workflow_execution_get_tool(args, scope)
            .await?;
        Ok(match result {
            ToolInvocationResult::Direct(payload) => {
                let mut payload = payload;
                if let Some(tool) = payload.get_mut("tool") {
                    *tool = serde_json::Value::String("aegis.workflow.status".to_string());
                }
                if let Some(repo) = &self.workflow_execution_repo {
                    super::run_steps::add_steps(repo.as_ref(), &mut payload).await;
                }
                ToolInvocationResult::Direct(payload)
            }
            ToolInvocationResult::DispatchRequired(action) => {
                ToolInvocationResult::DispatchRequired(action)
            }
        })
    }

    /// Handle `aegis.workflow.wait` — block until a workflow execution reaches a terminal state.
    pub(super) async fn invoke_aegis_workflow_wait_tool(
        &self,
        args: &mut Value,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let execution_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.wait requires 'execution_id' string".to_string(),
                )
            })?;
        let execution_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(execution_id_str).map_err(|error| {
                SealSessionError::InvalidArguments(format!(
                    "aegis.workflow.wait: invalid execution_id UUID: {error}"
                ))
            })?,
        );

        let repo = match &self.workflow_execution_repo {
            Some(repo) => repo,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.wait",
                    "error": "Workflow execution repository not configured"
                })));
            }
        };

        // `aegis.execute.wait` is this tool.
        let bounds = super::wait_bounds(args, 5, 300);
        let timeout = bounds.timeout_secs;

        loop {
            match repo.find_by_id_for_tenant(&tenant_id, execution_id).await {
                Ok(Some(execution)) => {
                    let status_str = format!("{:?}", execution.status).to_lowercase();
                    let is_terminal = matches!(
                        execution.status,
                        crate::domain::execution::ExecutionStatus::Completed
                            | crate::domain::execution::ExecutionStatus::Failed
                            | crate::domain::execution::ExecutionStatus::Cancelled
                    );

                    if is_terminal {
                        let mut answer = serde_json::json!({
                            "tool": "aegis.workflow.wait",
                            "execution_id": execution_id_str,
                            "workflow_id": execution.workflow_id.to_string(),
                            "status": status_str,
                            "current_state": execution.current_state.as_str(),
                            "running_states": execution.running_states.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                            "blackboard": execution.blackboard.data(),
                            "last_output": execution.final_output,
                            "started_at": execution.started_at,
                            "last_transition_at": execution.last_transition_at,
                        });
                        // AEGIS ADR-005 I9 (P4): the files each completed
                        // step execution produced, in the steps' start
                        // order, each naming its execution. With no record
                        // read the key is absent: never "no files".
                        match &self.execution_repository {
                            Some(executions) => match executions
                                .find_by_workflow_execution_for_tenant(&tenant_id, execution_id.0)
                                .await
                            {
                                Ok(steps) => {
                                    let files: Vec<Value> = steps
                                        .iter()
                                        .filter(|step| {
                                            step.status
                                                == crate::domain::execution::ExecutionStatus::Completed
                                        })
                                        .flat_map(|step| {
                                            step.produced_files().iter().map(move |file| {
                                                serde_json::json!({
                                                    "execution_id": step.id.0.to_string(),
                                                    "path": file.path,
                                                    "size_bytes": file.size_bytes,
                                                    "content_type": file.content_type,
                                                })
                                            })
                                        })
                                        .collect();
                                    answer["produced_files"] = Value::Array(files);
                                }
                                Err(error) => tracing::warn!(
                                    workflow_execution_id = %execution_id_str,
                                    %error,
                                    "aegis.workflow.wait: step executions not read; \
                                     answering no produced_files"
                                ),
                            },
                            None => tracing::warn!(
                                workflow_execution_id = %execution_id_str,
                                "aegis.workflow.wait: no execution repository configured; \
                                 answering no produced_files"
                            ),
                        }
                        // AEGIS ADR-005 O6 (Q6): a failed run answers why, the
                        // last WorkflowExecutionFailed event's `error` (a step
                        // refused at start says "Execution refused: ...").
                        if let Some(reason) = failure_reason(repo.as_ref(), &execution).await {
                            answer["error"] = Value::String(reason);
                        }
                        return Ok(ToolInvocationResult::Direct(answer));
                    }

                    if std::time::Instant::now() >= bounds.deadline {
                        return Ok(ToolInvocationResult::Direct(serde_json::json!({
                            "tool": "aegis.workflow.wait",
                            "execution_id": execution_id_str,
                            "status": status_str,
                            "current_state": execution.current_state.as_str(),
                            "running_states": execution.running_states.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
                            "waiting_for_room": self.waiting_for_room(&tenant_id, execution_id.0).await,
                            "waiting_for_runner": self.waiting_for_runner(&tenant_id, execution_id.0).await,
                            "timed_out": true,
                            "message": format!("Workflow execution still {} after {}s timeout", status_str, timeout),
                        })));
                    }

                    tokio::time::sleep(bounds.pause()).await;
                }
                Ok(None) => {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.workflow.wait",
                        "error": format!("Workflow execution '{execution_id_str}' not found")
                    })));
                }
                Err(error) => {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.workflow.wait",
                        "error": format!("Failed to query workflow execution: {error}")
                    })));
                }
            }
        }
    }

    pub(super) async fn invoke_aegis_workflow_generate_tool(
        &self,
        args: &mut Value,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        // AEGIS ADR-131 U6: the goal this generation is started for, checked
        // before anything starts.
        let goal_id = match self
            .goal_for_start("aegis.workflow.generate", args, caller_identity, _scope)
            .await?
        {
            Ok(goal_id) => goal_id,
            Err(refused) => return Ok(refused),
        };
        let input = args.get("input").and_then(|v| v.as_str()).ok_or_else(|| {
            SealSessionError::InvalidArguments(
                "aegis.workflow.generate requires 'input' string".to_string(),
            )
        })?;

        let mut payload = serde_json::json!({ "input": input });
        // Zaru ADR-0055 D14: the dispatch's binding choices ride in the
        // input's reserved key `contexts`.
        super::context_args::carry_contexts(args, &mut payload)?;
        super::repository_args::carry_repositories(args, &mut payload)?;
        // AEGIS ADR-126, Update of 2026-10-07 (2), clauses 3 and 3a: the
        // conversation the run was started from, only as the facade wrote it.
        super::context_args::carry_conversation(args, &mut payload);
        super::context_args::carry_started_from(args, &mut payload);

        let start_use_case = match &self.start_workflow_execution_use_case {
            Some(uc) => uc,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.generate",
                    "error": "Workflow execution service not configured"
                })));
            }
        };

        // Started as the person who called the tool, its initiator: the
        // agents its states run act for that person (AEGIS ADR-132 H6).
        match start_use_case
            .start_execution_for_tenant(
                &tenant_id,
                crate::application::start_workflow_execution::StartWorkflowExecutionRequest {
                    // aa ITEM-417: the run may store what it makes, as new.
                    key_scopes: crate::domain::api_scope::with_mark(
                        _scope.key_scopes.as_deref(),
                        crate::domain::api_scope::GENERATES_WORKFLOW,
                    ),
                    // AEGIS ADR-164 W9: a run a workload starts records it.
                    workload_initiator: _scope.workload.clone(),
                    seal_attestation: _scope.seal_attestation.clone(),
                    workflow_id: "builtin-workflow-generator".to_string(),
                    input: payload,
                    blackboard: super::context_args::blackboard_of_unknown_input(args),
                    version: None,
                    tenant_id: Some(tenant_id.clone()),
                    security_context_name: Some("aegis-system-agent-runtime".to_string()),
                    intent: None,
                },
                caller_identity,
            )
            .await
        {
            Ok(started) => {
                if let Some(closed) = self
                    .bind_to_goal(
                        goal_id,
                        &started.execution_id,
                        crate::domain::goal::BoundKind::Workflow,
                    )
                    .await
                {
                    return Ok(ToolInvocationResult::Direct(closed));
                }
                Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.generate",
                    "execution_id": started.execution_id,
                    "status": "started"
                })))
            }
            Err(e) => Ok(ToolInvocationResult::Direct(
                super::start_refusals::start_refused(
                    "aegis.workflow.generate",
                    format!("Failed to start workflow generation: {e}"),
                    &e,
                ),
            )),
        }
    }

    pub(super) async fn invoke_aegis_workflow_logs_tool(
        &self,
        args: &mut Value,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let exec_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.logs requires 'execution_id' string".to_string(),
                )
            })?;

        let exec_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(&exec_id_str).map_err(|e| {
                SealSessionError::InvalidArguments(format!(
                    "aegis.workflow.logs: invalid execution_id UUID: {e}"
                ))
            })?,
        );

        let repo = match &self.workflow_execution_repo {
            Some(r) => r.clone(),
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.logs",
                    "error": "Workflow execution repository not configured"
                })));
            }
        };

        let all_tenants = Self::reads_every_tenant(args, _scope);
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let fetched = if all_tenants {
            // AEGIS ADR-129 D17: under an active escalation, any tenant's
            // workflow execution by its id: its own tenant, then the read.
            match repo.find_tenant_id_by_execution(exec_id).await {
                Ok(Some(own_tenant)) => repo.find_by_id_for_tenant(&own_tenant, exec_id).await,
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        } else {
            repo.find_by_id_for_tenant(&tenant_id, exec_id).await
        };
        let execution = match fetched {
            Ok(Some(e)) => e,
            Ok(None) => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.logs",
                    "error": format!("Workflow execution '{exec_id_str}' not found")
                })));
            }
            Err(e) => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.logs",
                    "error": format!("Failed to fetch execution: {e}")
                })));
            }
        };

        // One step's output, of the run found above.
        if args.get("log").is_some_and(|log| !log.is_null()) {
            const TOOL: &str = "aegis.workflow.logs";
            let log = uuid_argument(args, TOOL, "log")?;
            let own_tenant = if all_tenants {
                execution.tenant_id.clone()
            } else {
                tenant_id
            };
            let ask = crate::application::run_steps::OutputAsk::of(|name| {
                args.get(name).and_then(Value::as_u64)
            });
            let answer = match &self.run_steps {
                Some(reader) => reader
                    .output(&own_tenant, exec_id, log, &ask)
                    .await
                    .map(|output| output.ok_or("This run has no such log")),
                None => Ok(Err("This node keeps no output of a run's steps")),
            };
            return Ok(read_answer(TOOL, answer));
        }

        let page = match read_workflow_log_page(repo.as_ref(), exec_id, args).await {
            Ok(page) => page,
            Err(e) => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.logs",
                    "error": format!("Failed to fetch execution events: {e}")
                })));
            }
        };

        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "tool": "aegis.workflow.logs",
            "execution_id": exec_id_str,
            "status": format!("{:?}", execution.status).to_lowercase(),
            "workflow_id": execution.workflow_id.to_string(),
            "events": page.events,
            "total": page.total,
            "limit": page.limit,
            "offset": page.offset,
            "has_more": page.has_more,
        })))
    }

    /// Handler for `aegis.workflow.cancel` — cancels a running workflow execution.
    pub(super) async fn invoke_aegis_workflow_cancel_tool(
        &self,
        args: &mut Value,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // ADR-097: bind/verify the requested tenant against the authenticated
        // scope before any execution control is invoked. Without this gate any
        // caller could cancel any tenant's workflow execution by guessing its
        // UUID.
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;

        let exec_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.cancel requires 'execution_id' string".to_string(),
                )
            })?;

        let exec_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(exec_id_str).map_err(|e| {
                SealSessionError::InvalidArguments(format!(
                    "aegis.workflow.cancel: invalid execution_id UUID: {e}"
                ))
            })?,
        );

        // Pre-flight tenant validation: a foreign-tenant execution must not
        // reach the control port. `find_by_id_for_tenant` returns `Ok(None)`
        // for an execution that does not belong to `tenant_id`.
        if let Some(repo) = &self.workflow_execution_repo {
            match repo.find_by_id_for_tenant(&tenant_id, exec_id).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.workflow.cancel",
                        "cancelled": false,
                        "error": format!("Workflow execution '{exec_id_str}' not found")
                    })));
                }
                Err(error) => {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.workflow.cancel",
                        "cancelled": false,
                        "error": format!("Failed to verify workflow execution tenancy: {error}")
                    })));
                }
            }
        }

        // AEGIS ADR-140, Update of 2026-12-23 (2): a workload cancels only a
        // run its own binding started, by the run's record. Any other run,
        // and one whose record cannot be read, is answered as a run that does
        // not exist.
        if let Some(caller) = scope.workload_binding() {
            let run = match &self.workflow_execution_repo {
                Some(repo) => repo.find_by_id_for_tenant(&tenant_id, exec_id).await,
                None => Ok(None),
            };
            let started_by = run
                .ok()
                .flatten()
                .and_then(|run| run.workload_initiator)
                .map(|workload| (workload.binding.id, workload.issuer));
            if started_by != Some(caller) {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.cancel",
                    "cancelled": false,
                    "error": format!("Workflow execution '{exec_id_str}' not found")
                })));
            }
        }

        let port = match &self.workflow_execution_control {
            Some(p) => p,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.cancel",
                    "error": "Workflow execution control port not configured"
                })));
            }
        };

        // AEGIS ADR-131 U39: the cancel ends this one workflow execution and
        // leaves the goal it is bound to as it was; `aegis.goal.cancel` ends
        // the goal.
        match port.cancel_workflow_execution(&tenant_id, exec_id).await {
            Ok(()) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.cancel",
                "cancelled": true,
                "execution_id": exec_id_str
            }))),
            Err(e) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.cancel",
                "cancelled": false,
                "error": format!("Failed to cancel workflow execution: {e}")
            }))),
        }
    }

    /// `aegis.workflow.signal` called in `execution_id`. A Human gate is
    /// answered by its person, on their own control or over MCP (AEGIS ADR-141
    /// CLAUSE-1158), so a call made in an execution or a workflow run is
    /// refused, whomever it acts for, and the gate stays open.
    pub(super) async fn answer_gate_from(
        &self,
        execution_id: crate::domain::execution::ExecutionId,
        args: &mut Value,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let sentence = match self
            .made_in_a_run(&scope.authenticated_tenant, execution_id)
            .await
        {
            Ok(false) => {
                return self
                    .invoke_aegis_workflow_signal_tool(args, caller_identity, scope)
                    .await;
            }
            Ok(true) => A_PERSON_ANSWERS,
            Err(error) => {
                tracing::warn!(%execution_id, %error, "the caller of a gate's answer is unread");
                "This step waits for a person, and the place this call was made in could not be \
                 read. The step stays open; try again."
            }
        };
        Ok(gate_left_open(sentence))
    }

    /// Whether `execution_id`, the id a call is made in, is an execution's or
    /// a workflow run's. A person's own session has a record of neither. The
    /// error is a store that does not answer.
    async fn made_in_a_run(
        &self,
        tenant_id: &crate::domain::tenant::TenantId,
        execution_id: crate::domain::execution::ExecutionId,
    ) -> anyhow::Result<bool> {
        use crate::domain::repository::RepositoryError;
        match self
            .execution_service
            .get_execution_unscoped(execution_id)
            .await
        {
            Ok(_) => return Ok(true),
            // An execution with no record is an error of no repository.
            Err(e) if e.chain().any(|cause| cause.is::<RepositoryError>()) => return Err(e),
            Err(_) => {}
        }
        match &self.workflow_execution_repo {
            Some(runs) => Ok(runs
                .find_by_id_for_tenant(tenant_id, execution_id)
                .await?
                .is_some()),
            None => Ok(false),
        }
    }

    /// Handler for `aegis.workflow.signal` — sends human input to a paused workflow.
    ///
    /// The signal names who answered as `answered_by`: the person's sub, or a
    /// service account's client id; none when the call acts for nobody.
    pub(super) async fn invoke_aegis_workflow_signal_tool(
        &self,
        args: &mut Value,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // ADR-097: signal injection is more dangerous than read — without the
        // tenant gate any caller could deliver a human-input payload into a
        // paused workflow waiting on someone else's tenant. Bind/verify the
        // requested tenant against the authenticated scope first.
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;

        let exec_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.signal requires 'execution_id' string".to_string(),
                )
            })?;

        let exec_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(exec_id_str).map_err(|e| {
                SealSessionError::InvalidArguments(format!(
                    "aegis.workflow.signal: invalid execution_id UUID: {e}"
                ))
            })?,
        );

        let response = args
            .get("response")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.signal requires 'response' string".to_string(),
                )
            })?
            .to_string();
        let feedback = args
            .get("feedback")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        // Pre-flight tenant validation against the workflow execution
        // repository — a foreign-tenant execution must not receive a signal.
        // Within the tenant, only the run's starter, an operator or, for a
        // run a workload started, the workspace's approvers answer its gate
        // (security W93); anyone else is answered as for a run they cannot
        // see.
        if let Some(repo) = &self.workflow_execution_repo {
            let run = match repo.find_by_id_for_tenant(&tenant_id, exec_id).await {
                Ok(run) => run,
                Err(error) => {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.workflow.signal",
                        "signalled": false,
                        "error": format!("Failed to verify workflow execution tenancy: {error}")
                    })));
                }
            };
            let starter_or_operator = run.as_ref().is_some_and(|run| {
                crate::domain::gate_answer::may_answer_gate(
                    run.initiating_user_sub.as_deref(),
                    caller_identity,
                    // An operator answers by role, identity or escalation
                    // (DEC-73 c14, ITEM-260).
                    scope.decides_approvals(),
                )
            });
            let by_workload = run.is_some_and(|run| run.workload_initiator.is_some());
            let approver = match (&self.tool_approval_service, caller_identity) {
                (Some(approvals), Some(caller)) if by_workload && !starter_or_operator => {
                    approvals.answers_workload_gates(&tenant_id, caller).await
                }
                _ => false,
            };
            if !starter_or_operator && !approver {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.signal",
                    "signalled": false,
                    "error": format!("Workflow execution '{exec_id_str}' not found")
                })));
            }
        }

        let port = match &self.workflow_execution_control {
            Some(p) => p,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.signal",
                    "error": "Workflow execution control port not configured"
                })));
            }
        };

        let answered_by = signal_answerer(caller_identity);
        match port
            .signal_workflow_execution(
                &tenant_id,
                exec_id,
                &response,
                feedback.as_deref(),
                answered_by.as_deref(),
            )
            .await
        {
            Ok(()) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.signal",
                "signalled": true,
                "execution_id": exec_id_str
            }))),
            Err(e) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.signal",
                "signalled": false,
                "error": format!("Failed to signal workflow execution: {e}")
            }))),
        }
    }

    /// Handler for `aegis.workflow.remove` — removes a workflow execution
    /// record. It asks who may remove it first and whether the run has ended
    /// second, so that nobody else learns that there is a run.
    pub(super) async fn invoke_aegis_workflow_remove_tool(
        &self,
        args: &mut Value,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        // ADR-097: bind/verify the requested tenant against the authenticated
        // scope before any execution data is deleted. Without this gate any
        // caller could delete the audit/history record of another tenant's
        // workflow execution by guessing its UUID.
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;

        let exec_id_str = args
            .get("execution_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.remove requires 'execution_id' string".to_string(),
                )
            })?;

        let exec_id = crate::domain::execution::ExecutionId(
            uuid::Uuid::parse_str(exec_id_str).map_err(|e| {
                SealSessionError::InvalidArguments(format!(
                    "aegis.workflow.remove: invalid execution_id UUID: {e}"
                ))
            })?,
        );

        let not_removed = |why: String| {
            Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.remove",
                "removed": false,
                "error": why
            })))
        };

        // A run of another tenant, one the caller may not remove and one on
        // a node that keeps no workflow runs are all answered as unknown.
        let run = match &self.workflow_execution_repo {
            Some(repo) => match repo.find_by_id_for_tenant(&tenant_id, exec_id).await {
                Ok(run) => run,
                Err(error) => {
                    tracing::error!(%error, execution = %exec_id, "a run to remove could not be read");
                    return not_removed(
                        "Failed to remove workflow execution: the run could not be read"
                            .to_string(),
                    );
                }
            },
            None => None,
        };
        let may = match &run {
            Some(run) => {
                crate::application::run_access::may_remove_run(
                    caller_identity,
                    scope.decides_approvals(),
                    &tenant_id,
                    run.initiating_user_sub.as_deref(),
                )
                .await
            }
            None => false,
        };
        if !may {
            return not_removed(format!("Workflow execution '{exec_id_str}' not found"));
        }

        let port = match &self.workflow_execution_control {
            Some(p) => p,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.remove",
                    "error": "Workflow execution control port not configured"
                })));
            }
        };

        match port.remove_workflow_execution(&tenant_id, exec_id).await {
            Ok(()) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.remove",
                "removed": true,
                "execution_id": exec_id_str
            }))),
            Err(error) => {
                let why = match error.downcast_ref::<crate::domain::execution::ExecutionError>() {
                    Some(refusal) => refusal.to_string(),
                    None => {
                        tracing::error!(%error, execution = %exec_id, "a run could not be removed");
                        "the run could not be deleted".to_string()
                    }
                };
                not_removed(format!("Failed to remove workflow execution: {why}"))
            }
        }
    }

    pub(super) async fn invoke_aegis_workflow_list_tool(
        &self,
        args: &mut Value,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let repo = match &self.workflow_repository {
            Some(repo) => repo,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.list",
                    "error": "Workflow repository not configured"
                })));
            }
        };

        use crate::domain::repository::{StatusFilter, WorkflowListing};
        let listing = match args.get("scope").and_then(|v| v.as_str()) {
            Some("global") => WorkflowListing::Global,
            Some("visible") => WorkflowListing::Visible(&tenant_id),
            _ => WorkflowListing::Tenant(&tenant_id),
        };
        // AEGIS ADR-173 D6: an inline spec's version is listed only to a
        // caller that asks for it, and is marked.
        let include_ephemeral = args
            .get("include_ephemeral")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let workflows = repo
            .list_shown(listing, StatusFilter::Active, include_ephemeral)
            .await
            .map_err(|e| {
                SealSessionError::InternalError(format!("Failed to list workflows: {e}"))
            })?;

        let entries: Vec<serde_json::Value> = workflows
            .iter()
            .map(|(w, ephemeral)| {
                let mut entry = serde_json::json!({
                    "id": w.id.0.to_string(),
                    "name": w.metadata.name,
                    "version": w.metadata.version.clone().unwrap_or_default(),
                    "scope": w.scope.to_string(),
                    "initial_state": w.spec.initial_state,
                    "description": w.metadata.description,
                    "labels": w.metadata.labels,
                    "input_schema": w.metadata.input_schema,
                });
                if *ephemeral {
                    entry["ephemeral"] = serde_json::Value::Bool(true);
                }
                entry
            })
            .collect();

        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "tool": "aegis.workflow.list",
            "count": entries.len(),
            "workflows": entries
        })))
    }

    pub(super) async fn invoke_aegis_workflow_promote_tool(
        &self,
        args: &mut Value,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        security_context: &crate::domain::security_context::SecurityContext,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let name = args.get("name").and_then(|v| v.as_str()).ok_or_else(|| {
            SealSessionError::InvalidArguments(
                "aegis.workflow.promote requires 'name' string".to_string(),
            )
        })?;

        let target_scope_str = args
            .get("target_scope")
            .and_then(|v| v.as_str())
            .unwrap_or("global");

        let target_scope: crate::domain::workflow::WorkflowScope =
            target_scope_str.parse().map_err(|_| {
                SealSessionError::InvalidArguments(format!(
                    "Invalid target_scope '{target_scope_str}': expected 'tenant' or 'global'"
                ))
            })?;

        let repo = match &self.workflow_repository {
            Some(repo) => repo,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.promote",
                    "error": "Workflow repository not configured"
                })));
            }
        };

        // Resolve workflow by name or ID
        let workflow = match repo.find_by_name_for_tenant(&tenant_id, name).await {
            Ok(Some(w)) => w,
            _ => {
                if let Ok(uuid) = uuid::Uuid::parse_str(name) {
                    match repo
                        .find_by_id_for_tenant(
                            &tenant_id,
                            crate::domain::workflow::WorkflowId(uuid),
                        )
                        .await
                    {
                        Ok(Some(w)) => w,
                        _ => {
                            return Ok(ToolInvocationResult::Direct(serde_json::json!({
                                "tool": "aegis.workflow.promote",
                                "error": "Workflow not found"
                            })));
                        }
                    }
                } else {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.workflow.promote",
                        "error": "Workflow not found"
                    })));
                }
            }
        };

        let requester = Self::resolve_scope_change_requester(
            caller_identity,
            security_context,
            &tenant_id,
            _scope,
        );

        let scope_service = self.workflow_scope_service(repo);

        match scope_service
            .change_scope(workflow.id, target_scope.clone(), &requester)
            .await
        {
            Ok(()) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.promote",
                "promoted": true,
                "workflow_id": workflow.id.0.to_string(),
                "name": workflow.metadata.name,
                "previous_scope": workflow.scope.to_string(),
                "new_scope": target_scope.to_string()
            }))),
            Err(e) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.promote",
                "promoted": false,
                "error": format!("{e}")
            }))),
        }
    }

    pub(super) async fn invoke_aegis_workflow_demote_tool(
        &self,
        args: &mut Value,
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        security_context: &crate::domain::security_context::SecurityContext,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let name = args.get("name").and_then(|v| v.as_str()).ok_or_else(|| {
            SealSessionError::InvalidArguments(
                "aegis.workflow.demote requires 'name' string".to_string(),
            )
        })?;

        let target_scope_str = args
            .get("target_scope")
            .and_then(|v| v.as_str())
            .unwrap_or("tenant");

        let target_scope: crate::domain::workflow::WorkflowScope =
            target_scope_str.parse().map_err(|_| {
                SealSessionError::InvalidArguments(format!(
                    "Invalid target_scope '{target_scope_str}': expected 'tenant' or 'global'"
                ))
            })?;

        let repo = match &self.workflow_repository {
            Some(repo) => repo,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.demote",
                    "error": "Workflow repository not configured"
                })));
            }
        };

        // Resolve workflow by name or ID
        let workflow = match repo.find_by_name_for_tenant(&tenant_id, name).await {
            Ok(Some(w)) => w,
            _ => {
                if let Ok(uuid) = uuid::Uuid::parse_str(name) {
                    match repo
                        .find_by_id_for_tenant(
                            &tenant_id,
                            crate::domain::workflow::WorkflowId(uuid),
                        )
                        .await
                    {
                        Ok(Some(w)) => w,
                        _ => {
                            return Ok(ToolInvocationResult::Direct(serde_json::json!({
                                "tool": "aegis.workflow.demote",
                                "error": "Workflow not found"
                            })));
                        }
                    }
                } else {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.workflow.demote",
                        "error": "Workflow not found"
                    })));
                }
            }
        };

        let requester = Self::resolve_scope_change_requester(
            caller_identity,
            security_context,
            &tenant_id,
            _scope,
        );

        let scope_service = self.workflow_scope_service(repo);

        match scope_service
            .change_scope(workflow.id, target_scope.clone(), &requester)
            .await
        {
            Ok(()) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.demote",
                "demoted": true,
                "workflow_id": workflow.id.0.to_string(),
                "name": workflow.metadata.name,
                "previous_scope": workflow.scope.to_string(),
                "new_scope": target_scope.to_string()
            }))),
            Err(e) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.demote",
                "demoted": false,
                "error": format!("{e}")
            }))),
        }
    }

    pub(super) async fn invoke_aegis_workflow_export_tool(
        &self,
        args: &mut Value,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let name = args.get("name").and_then(|v| v.as_str()).ok_or_else(|| {
            SealSessionError::InvalidArguments(
                "aegis.workflow.export requires 'name' string".to_string(),
            )
        })?;

        let repo = match &self.workflow_repository {
            Some(repo) => repo,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.export",
                    "error": "Workflow repository not configured"
                })));
            }
        };

        let workflow = match repo.resolve_by_name(&tenant_id, name).await {
            Ok(Some(w)) => w,
            _ => {
                if let Ok(uuid) = uuid::Uuid::parse_str(name) {
                    match repo
                        .find_by_id_visible(&tenant_id, crate::domain::workflow::WorkflowId(uuid))
                        .await
                    {
                        Ok(Some(w)) => w,
                        _ => {
                            return Ok(ToolInvocationResult::Direct(serde_json::json!({
                                "tool": "aegis.workflow.export",
                                "error": "Workflow not found"
                            })));
                        }
                    }
                } else {
                    return Ok(ToolInvocationResult::Direct(serde_json::json!({
                        "tool": "aegis.workflow.export",
                        "error": "Workflow not found or invalid UUID"
                    })));
                }
            }
        };

        let yaml = serde_yaml::to_string(&workflow).unwrap_or_default();
        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "tool": "aegis.workflow.export",
            "name": workflow.metadata.name,
            "manifest_yaml": yaml
        })))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn invoke_aegis_workflow_update_tool(
        &self,
        args: &mut Value,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        caller: Option<&crate::domain::iam::UserIdentity>,
        security_context_name: &str,
        // The conversation the call came from, where its card waits.
        conversation: Option<&str>,
        _scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, _scope)?;
        let manifest_yaml = args
            .get("manifest_yaml")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.update requires 'manifest_yaml' string".to_string(),
                )
            })?;

        let force = args.get("force").and_then(|v| v.as_bool()).unwrap_or(false);

        let workflow = match WorkflowParser::parse_yaml(manifest_yaml) {
            Ok(w) => w,
            Err(e) => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.update",
                    "updated": false,
                    "deterministic_validation": {
                        "passed": false,
                        "error": format!("Workflow parser validation failed: {}", e),
                    },
                    "error": format!("Workflow parser validation failed: {}", e),
                })));
            }
        };

        if let Err(e) = WorkflowValidator::check_for_cycles(&workflow) {
            return Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.update",
                "updated": false,
                "deterministic_validation": {
                    "passed": false,
                    "error": format!("Workflow cycle validation failed: {}", e),
                },
                "error": format!("Workflow cycle validation failed: {}", e),
            })));
        }

        let repo = match &self.workflow_repository {
            Some(repo) => repo,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.update",
                    "deterministic_validation": { "passed": true },
                    "error": "Workflow repository not configured"
                })));
            }
        };

        let _existing = match repo
            .find_by_name_for_tenant(&tenant_id, &workflow.metadata.name)
            .await
        {
            Ok(Some(w)) => w,
            _ => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.update",
                    "updated": false,
                    "deterministic_validation": { "passed": true },
                    "error": "Workflow not found"
                })));
            }
        };

        let register_workflow_use_case = match &self.register_workflow_use_case {
            Some(uc) => uc,
            None => {
                return Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.update",
                    "deterministic_validation": { "passed": true },
                    "error": "Workflow registration use case not configured"
                })));
            }
        };

        if let Some(card) = self
            .registration_consent_card(
                "aegis.workflow.update",
                &workflow,
                manifest_yaml,
                force,
                &tenant_id,
                execution_id,
                agent_id,
                caller.map(|identity| identity.sub.as_str()),
                security_context_name,
                conversation,
            )
            .await
        {
            return Ok(ToolInvocationResult::Direct(card));
        }

        match register_workflow_use_case
            .register_workflow_for_tenant(
                &tenant_id,
                manifest_yaml,
                force,
                crate::domain::workflow::WorkflowScope::Tenant,
                // A manifest that needs consent raised its card above.
                &crate::domain::workflow::RegistrationConsent::default(),
            )
            .await
        {
            Ok(meta) => {
                let persisted_path = self
                    .persist_generated_manifest(
                        "workflows",
                        &meta.name,
                        &meta.version,
                        manifest_yaml,
                    )
                    .map_err(|e| {
                        SealSessionError::InternalError(format!(
                            "Workflow updated but failed to persist manifest: {e}"
                        ))
                    })?;
                Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "tool": "aegis.workflow.update",
                    "updated": true,
                    "deterministic_validation": { "passed": true },
                    "warnings": self.workflow_warnings(&workflow),
                    "name": meta.name,
                    "workflow_id": meta.workflow_id,
                    "manifest_yaml": manifest_yaml,
                    "manifest_path": persisted_path
                })))
            }
            Err(e) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.update",
                "updated": false,
                "deterministic_validation": { "passed": true },
                "error": format!("Workflow update failed: {}", e)
            }))),
        }
    }

    /// Check a workflow manifest at once and start its creation: the
    /// manifest is parsed and checked for cycles and for its thresholded
    /// routing, and each judge is found among the agents the caller's tenant
    /// sees, then the built-in run [`WORKFLOW_CREATE_WORKFLOW_NAME`] is
    /// started as the caller, in the tenant resolved from the scope as
    /// `aegis.workflow.update` resolves it. Its one step judges the manifest
    /// and registers it on pass, so the call answers at once, with that
    /// run's id, and never waits on a judge. A tenant the caller may not name
    /// is refused before anything is checked or started.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn invoke_aegis_workflow_create_tool(
        &self,
        args: &mut Value,
        execution_id: crate::domain::execution::ExecutionId,
        agent_id: AgentId,
        iteration_number: u8,
        tool_audit_history: &[TrajectoryStep],
        caller_identity: Option<&crate::domain::iam::UserIdentity>,
        security_context_name: &str,
        // The conversation the call came from, where a consent card waits.
        conversation: Option<&str>,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let mut request = WorkflowCreateRequest::from_args(args)?;
        request.iteration_number = iteration_number;
        request.agent_id = Some(agent_id.0.to_string());
        request.tool_audit_history =
            Self::build_tool_audit_history(execution_id, iteration_number, tool_audit_history);
        // Where a consent card the run raises waits, and the context the
        // call came in under; never what the arguments say.
        request.conversation_id = conversation.map(str::to_string);
        request.security_context_name = Some(security_context_name.to_string());

        let tenant_id = Self::enforce_tenant_arg(args, scope)?;

        let workflow = match self.workflow_create_checks(&request, &tenant_id).await? {
            Ok((workflow, _)) => workflow,
            Err(refused) => return Ok(ToolInvocationResult::Direct(refused)),
        };

        // aa ITEM-417: held to the key's scopes here too. A generate run's
        // workflow is stored only as a new one, by a run that may do that and
        // nothing else a generate run may.
        let refused = |error: String| {
            Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.create",
                "deterministic_validation": {"passed": true},
                "deployed": false,
                "error": error,
            })))
        };
        let key_scopes = match crate::domain::api_scope::ApiScope::stores_only_new(
            scope.key_scopes.as_deref(),
            "aegis.workflow.create",
            &[crate::domain::api_scope::GENERATES_WORKFLOW],
        ) {
            Ok(false) => scope.key_scopes.clone(),
            Ok(true) => {
                let name = &workflow.metadata.name;
                if let Some(error) = self.not_new(&tenant_id, name, request.force).await {
                    return refused(error);
                }
                crate::domain::api_scope::with_mark(
                    scope.key_scopes.as_deref(),
                    crate::domain::api_scope::STORES_GENERATED_WORKFLOW,
                )
            }
            Err(sentence) => return refused(sentence),
        };

        let Some(start_use_case) = &self.start_workflow_execution_use_case else {
            return Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.create",
                "error": "Workflow execution service not configured"
            })));
        };

        // Started as the person who called the tool, so the run's judges act
        // for that person (AEGIS security-audits/015, C).
        match start_use_case
            .start_execution_for_tenant(
                &tenant_id,
                crate::application::start_workflow_execution::StartWorkflowExecutionRequest {
                    key_scopes,
                    // AEGIS ADR-164 W9: a run a workload starts records it.
                    workload_initiator: scope.workload.clone(),
                    seal_attestation: scope.seal_attestation.clone(),
                    workflow_id: WORKFLOW_CREATE_WORKFLOW_NAME.to_string(),
                    input: serde_json::json!({ "request": request.to_json().to_string() }),
                    blackboard: super::context_args::blackboard_of_unknown_input(args),
                    version: None,
                    tenant_id: Some(tenant_id.clone()),
                    security_context_name: Some("aegis-system-agent-runtime".to_string()),
                    intent: None,
                },
                caller_identity,
            )
            .await
        {
            Ok(started) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.create",
                "status": "started",
                "execution_id": started.execution_id,
                "deterministic_validation": {"passed": true},
                "deployed": false,
                "warnings": self.workflow_warnings(&workflow),
                "next": workflow_create_next_step(&started.execution_id),
            }))),
            Err(e) => Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.create",
                "error": format!("Failed to start the workflow's creation: {e}")
            }))),
        }
    }

    /// Why a workflow that may only be stored as a new one is not: `force`
    /// was asked, or the tenant sees a workflow of its name (aa ITEM-417).
    async fn not_new(&self, tenant_id: &TenantId, name: &str, force: bool) -> Option<String> {
        let Some(workflows) = self.workflow_repository.as_ref() else {
            return Some("the workflow registry is not configured".to_string());
        };
        match workflows.find_by_name_visible(tenant_id, name).await {
            Ok(None) if !force => None,
            Ok(_) => Some(super::agents::only_new_refusal(
                "workflow:deploy",
                name,
                force,
            )),
            Err(e) => Some(format!("whether '{name}' exists could not be read: {e}")),
        }
    }

    /// The checks `aegis.workflow.create` makes before anything is judged,
    /// made again by the run's step: the manifest parses, has no cycle and
    /// routes its thresholded states by score, and each judge is found among
    /// the agents `tenant_id` sees, by its name or its agent id. `Ok(Err)` is
    /// the answer refusing the manifest.
    async fn workflow_create_checks(
        &self,
        request: &WorkflowCreateRequest,
        tenant_id: &TenantId,
    ) -> Result<Result<(Workflow, Vec<(AgentId, f64)>), Value>, SealSessionError> {
        let workflow = match WorkflowParser::parse_yaml(&request.manifest_yaml) {
            Ok(w) => w,
            Err(e) => {
                return Ok(Err(serde_json::json!({
                    "tool": "aegis.workflow.create",
                    "deterministic_validation": {
                        "passed": false,
                        "error": format!("Workflow parser validation failed: {}", e),
                    },
                    "semantic_validation": {"passed": false},
                    "deployed": false
                })));
            }
        };

        if let Err(e) = WorkflowValidator::check_for_cycles(&workflow) {
            return Ok(Err(serde_json::json!({
                "tool": "aegis.workflow.create",
                "deterministic_validation": {
                    "passed": false,
                    "error": format!("Workflow cycle validation failed: {}", e),
                },
                "semantic_validation": {"passed": false},
                "deployed": false
            })));
        }

        let semantic_guard_violations =
            collect_thresholded_transition_semantic_violations(&workflow);
        if !semantic_guard_violations.is_empty() {
            return Ok(Err(serde_json::json!({
                "tool": "aegis.workflow.create",
                "deterministic_validation": {"passed": true},
                "semantic_validation": {
                    "passed": false,
                    "error": "Thresholded validator states must use explicit score-based routing. Use `score_below` for low-score outcomes and do not mix `on_success` with `score_*` transitions in the same state.",
                    "violations": semantic_guard_violations,
                },
                "deployed": false
            })));
        }

        if request.judge_agents.is_empty() {
            return Ok(Err(serde_json::json!({
                "tool": "aegis.workflow.create",
                "deterministic_validation": {"passed": true},
                "semantic_validation": {
                    "passed": false,
                    "error": "No judge agents provided",
                },
                "deployed": false
            })));
        }

        let mut judges: Vec<(AgentId, f64)> = Vec::with_capacity(request.judge_agents.len());
        // A judge is named by its name or by its agent id, among the agents
        // the tenant sees.
        for judge_name in &request.judge_agents {
            let judge_id = match uuid::Uuid::parse_str(judge_name) {
                Ok(id) => {
                    let id = AgentId(id);
                    self.agent_lifecycle
                        .get_agent_visible(tenant_id, id)
                        .await
                        .map_err(|e| {
                            SealSessionError::NotFound(format!(
                                "Judge agent '{judge_name}' not found: {e}"
                            ))
                        })?;
                    id
                }
                Err(_) => self
                    .agent_lifecycle
                    .lookup_agent_visible_for_tenant(tenant_id, judge_name)
                    .await
                    .map_err(|e| {
                        SealSessionError::InternalError(format!(
                            "Failed to lookup judge agent '{judge_name}': {e}"
                        ))
                    })?
                    .ok_or_else(|| {
                        SealSessionError::NotFound(format!("Judge agent '{judge_name}' not found"))
                    })?,
            };
            judges.push((judge_id, 1.0));
        }

        Ok(Ok((workflow, judges)))
    }

    /// The step of a run of [`WORKFLOW_CREATE_WORKFLOW_NAME`]: `request`'s
    /// manifest checked again, judged by its judges as part of the run, so
    /// each acts for the person who started it (AEGIS security-audits/015),
    /// and registered in `tenant_id` when they pass it. Answers what
    /// `aegis.workflow.create` answered when it judged in its own call. A
    /// manifest declaring `approval: unattended` is not registered by the
    /// step: once its judges pass it, the step raises the consent card to
    /// `person`, the run's person, in the conversation the create came from,
    /// and approving the card registers it (AEGIS ADR-164, Update of
    /// 2026-12-16, item 3).
    pub(super) async fn judge_and_register_workflow(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        person: Option<&str>,
        request: &WorkflowCreateRequest,
        // The run may store the workflow only as a new one (aa ITEM-417).
        only_new: bool,
    ) -> Result<Value, SealSessionError> {
        let (workflow, judges) = match self.workflow_create_checks(request, tenant_id).await? {
            Ok(checked) => checked,
            Err(refused) => return Ok(refused),
        };
        let not_new = |error: String| {
            serde_json::json!({
                "tool": "aegis.workflow.create",
                "deterministic_validation": {"passed": true},
                "deployed": false,
                "error": error,
            })
        };
        let name = &workflow.metadata.name;
        if only_new {
            if let Some(error) = self.not_new(tenant_id, name, request.force).await {
                return Ok(not_new(error));
            }
        }
        let manifest_yaml = request.manifest_yaml.as_str();
        let task_context = request.task_context.as_str();
        let min_score = request.min_score;
        let min_confidence = request.min_confidence;
        let force = request.force;

        let validation_service = self.validation_service.as_ref().ok_or_else(|| {
            SealSessionError::ConfigurationError(
                "Workflow semantic validation service not configured".to_string(),
            )
        })?;
        let register_workflow_use_case =
            self.register_workflow_use_case.as_ref().ok_or_else(|| {
                SealSessionError::ConfigurationError(
                    "Workflow registration use case not configured".to_string(),
                )
            })?;

        // The judges are told what the manifest's author was asked for apart
        // from what they score it for (zaru ITEM-2065).
        let semantic_request = crate::application::validation_service::workflow_manifest_judging(
            manifest_yaml,
            task_context,
            serde_json::json!({
                "validation_context": "workflow_create",
                "workflow_name": workflow.metadata.name,
                "state_count": workflow.spec.states.len(),
                "force": force,
                "task_context": task_context,
                "iteration_number": request.iteration_number,
                "tool_audit_history": request.tool_audit_history,
            }),
        );

        let agent_id = request
            .agent_id
            .as_deref()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .map(AgentId)
            .unwrap_or_default();

        // Each judge is waited for as long as its own manifest bounds its
        // execution (`spec.security.resources.timeout`, the supervisor's
        // default when it gives none): the supervisor ends a judge there, so
        // no judge is called timed out while it may still answer.
        let mut judge_bound_seconds = 0;
        for (judge_id, _) in &judges {
            let judge = self
                .agent_lifecycle
                .get_agent_visible(tenant_id, *judge_id)
                .await
                .map_err(|e| {
                    SealSessionError::NotFound(format!("Judge agent '{judge_id}' not found: {e}"))
                })?;
            judge_bound_seconds = judge_bound_seconds.max(judge.manifest.execution_bound_seconds());
        }

        // A judge that fails is the manifest's semantic validation failing,
        // answered in the words the judges' failure gives.
        let semantic_consensus = match validation_service
            .validate_with_judges(
                crate::domain::execution::ExecutionId(run),
                agent_id,
                0,
                semantic_request,
                judges,
                Some(ConsensusConfig {
                    strategy: ConsensusStrategy::WeightedAverage,
                    threshold: Some(min_score),
                    min_agreement_confidence: Some(min_confidence),
                    n: None,
                    min_judges_required: 1,
                    confidence_weighting: Some(ConfidenceWeighting::default()),
                }),
                judge_bound_seconds,
                500,
                tenant_id,
                &crate::application::validation_service::JudgeAttribution::workflow_step(Some(run)),
            )
            .await
        {
            Ok(consensus) => consensus,
            Err(e) => {
                return Ok(serde_json::json!({
                    "tool": "aegis.workflow.create",
                    "deterministic_validation": {"passed": true},
                    // The judges gave no verdict: `judged: false` with
                    // their error, never a score (zaru ITEM-757, within
                    // ADR-054's Update of 2026-12-17, C3).
                    "semantic_validation": {
                        "passed": false,
                        "judged": false,
                        "error": format!("{e:#}"),
                    },
                    "deployed": false
                }));
            }
        };

        let semantic_passed = semantic_consensus.final_score >= min_score
            && semantic_consensus.consensus_confidence >= min_confidence;

        if !semantic_passed {
            return Ok(serde_json::json!({
                "tool": "aegis.workflow.create",
                "deterministic_validation": {"passed": true},
                "semantic_validation": {
                    "passed": false,
                    "judged": true,
                    "score": semantic_consensus.final_score,
                    "confidence": semantic_consensus.consensus_confidence,
                    "thresholds": {
                        "min_score": min_score,
                        "min_confidence": min_confidence
                    },
                    "strategy": semantic_consensus.strategy,
                    // Each judge's reasoning, signals and execution: a score
                    // alone tells nobody what to change (zaru ITEM-2065).
                    "judges": crate::application::validation_service::judges_own_verdicts(&semantic_consensus),
                },
                "deployed": false
            }));
        }

        // Judging takes minutes: the name may have been taken meanwhile.
        if only_new {
            if let Some(error) = self.not_new(tenant_id, name, force).await {
                return Ok(not_new(error));
            }
        }

        if let Some(card) = self
            .registration_consent_card(
                "aegis.workflow.create",
                &workflow,
                manifest_yaml,
                force,
                tenant_id,
                crate::domain::execution::ExecutionId(run),
                agent_id,
                person,
                request
                    .security_context_name
                    .as_deref()
                    .unwrap_or("aegis-system-agent-runtime"),
                request.conversation_id.as_deref(),
            )
            .await
        {
            return Ok(card);
        }

        match register_workflow_use_case
            .register_workflow_for_tenant(
                tenant_id,
                manifest_yaml,
                force,
                crate::domain::workflow::WorkflowScope::Tenant,
                // A manifest that needs consent raised its card above.
                &crate::domain::workflow::RegistrationConsent::default(),
            )
            .await
        {
            Ok(registered) => {
                let persisted_path = self
                    .persist_generated_manifest(
                        "workflows",
                        &registered.name,
                        &registered.version,
                        manifest_yaml,
                    )
                    .map_err(|e| {
                        SealSessionError::InternalError(format!(
                            "Workflow deployed but failed to persist manifest: {e}"
                        ))
                    })?;
                Ok(serde_json::json!({
                    "tool": "aegis.workflow.create",
                    "deterministic_validation": {"passed": true},
                    "semantic_validation": {
                        "passed": true,
                        "score": semantic_consensus.final_score,
                        "confidence": semantic_consensus.consensus_confidence,
                        "strategy": semantic_consensus.strategy,
                    },
                    "deployed": true,
                    "workflow": {
                        "workflow_id": registered.workflow_id,
                        "name": registered.name,
                        "version": registered.version,
                        "status": registered.status
                    },
                    "manifest_yaml": manifest_yaml,
                    "manifest_path": persisted_path
                }))
            }
            Err(e) => {
                let err_str = e.to_string();
                if err_str.contains("already exists") {
                    let wf_version = workflow.metadata.version.clone().unwrap_or_default();
                    Ok(serde_json::json!({
                        "tool": "aegis.workflow.create",
                        "status": "conflict",
                        "error": format!(
                            "Workflow '{}' version '{}' is already registered. Increment the version (e.g. to '{}.1') in the manifest and retry.",
                            workflow.metadata.name,
                            wf_version,
                            wf_version,
                        ),
                        "hint": "increment_version"
                    }))
                } else {
                    Ok(serde_json::json!({
                        "tool": "aegis.workflow.create",
                        "deterministic_validation": {"passed": true},
                        "semantic_validation": {
                            "passed": true,
                            "score": semantic_consensus.final_score,
                            "confidence": semantic_consensus.consensus_confidence,
                            "strategy": semantic_consensus.strategy,
                        },
                        "deployed": false,
                        "errors": [format!("Workflow registration failed: {}", e)]
                    }))
                }
            }
        }
    }

    pub(super) fn persist_generated_manifest(
        &self,
        kind: &str,
        name: &str,
        version: &str,
        manifest_yaml: &str,
    ) -> std::io::Result<Option<String>> {
        let Some(root) = &self.generated_manifests_root else {
            return Ok(None);
        };

        let safe_name = sanitize_segment(name);
        let safe_version = sanitize_segment(version);
        let target_dir = root.join(kind).join(safe_name);
        std::fs::create_dir_all(&target_dir)?;

        let file_path = target_dir.join(format!("{safe_version}.yaml"));
        std::fs::write(&file_path, manifest_yaml)?;
        Ok(Some(path_to_string(&file_path)))
    }
}

/// The built-in workflow `aegis.workflow.create` starts: its one step,
/// `workflow_create`, judges the manifest and registers it on pass.
pub(super) const WORKFLOW_CREATE_WORKFLOW_NAME: &str = "builtin-workflow-create";

/// How long, in seconds, the answer of `aegis.workflow.create` tells its
/// caller to wait on the run at a time, under an MCP caller's own limit.
const WORKFLOW_CREATE_WAIT_SECONDS: u64 = 45;

/// What `aegis.workflow.create`'s answer tells its caller to do next.
fn workflow_create_next_step(execution_id: &str) -> String {
    format!(
        "The workflow is not registered yet: its judges are judging it. Call aegis.workflow.wait with execution_id {execution_id} and timeout_seconds {WORKFLOW_CREATE_WAIT_SECONDS}, and again while it answers timed_out: true. When the run ends, its blackboard's outcome is created, with the workflow's name and version, or not_created, with the reason."
    )
}

/// What `aegis.workflow.create` judges and registers: the tool's arguments,
/// carried to its run's step as one JSON object.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct WorkflowCreateRequest {
    pub(super) manifest_yaml: String,
    pub(super) task_context: String,
    pub(super) min_score: f64,
    pub(super) min_confidence: f64,
    pub(super) force: bool,
    /// Each judge by its name or its agent id.
    pub(super) judge_agents: Vec<String>,
    /// The try of the calling agent's execution, given to the judges.
    pub(super) iteration_number: u8,
    /// The calling agent's tool calls, given to the judges.
    pub(super) tool_audit_history: Value,
    /// The calling agent, when an agent called.
    pub(super) agent_id: Option<String>,
    /// The conversation the call came from, where a consent card the run
    /// raises waits; set by the tool, never read from its arguments.
    pub(super) conversation_id: Option<String>,
    /// The security context the call came in under; set by the tool.
    pub(super) security_context_name: Option<String>,
}

impl WorkflowCreateRequest {
    /// Read from the tool's arguments, or from the request a run carries:
    /// `manifest_yaml` is required; `judge_agents` absent names the default
    /// judge `code-quality-judge`.
    pub(super) fn from_args(args: &Value) -> Result<Self, SealSessionError> {
        let manifest_yaml = args
            .get("manifest_yaml")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.create requires 'manifest_yaml' string".to_string(),
                )
            })?;
        Ok(Self {
            manifest_yaml,
            task_context: args
                .get("task_context")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            min_score: args
                .get("min_score")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.8),
            min_confidence: args
                .get("min_confidence")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.7),
            force: args.get("force").and_then(|v| v.as_bool()).unwrap_or(false),
            judge_agents: args
                .get("judge_agents")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_else(|| vec!["code-quality-judge".to_string()]),
            iteration_number: args
                .get("iteration_number")
                .and_then(|v| v.as_u64())
                .and_then(|n| u8::try_from(n).ok())
                .unwrap_or(0),
            tool_audit_history: args
                .get("tool_audit_history")
                .cloned()
                .unwrap_or(Value::Null),
            agent_id: args
                .get("agent_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            conversation_id: args
                .get("conversation_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            security_context_name: args
                .get("security_context_name")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        })
    }

    /// The request as its run carries it, read back by [`Self::from_args`].
    pub(super) fn to_json(&self) -> Value {
        serde_json::json!({
            "manifest_yaml": self.manifest_yaml,
            "task_context": self.task_context,
            "min_score": self.min_score,
            "min_confidence": self.min_confidence,
            "force": self.force,
            "judge_agents": self.judge_agents,
            "iteration_number": self.iteration_number,
            "tool_audit_history": self.tool_audit_history,
            "agent_id": self.agent_id,
            "conversation_id": self.conversation_id,
            "security_context_name": self.security_context_name,
        })
    }
}

pub(super) fn sanitize_segment(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return "unversioned".to_string();
    }

    let sanitized: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();

    // Prevent path traversal patterns after character substitution.
    // Treat empty or traversal-like segments as a safe default.
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." || sanitized.contains("..") {
        "unversioned".to_string()
    } else {
        sanitized
    }
}

pub(super) fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub(super) fn collect_thresholded_transition_semantic_violations(
    workflow: &Workflow,
) -> Vec<String> {
    workflow
        .spec
        .states
        .iter()
        .flat_map(|(state_name, state)| {
            let has_thresholded_score_transition = state
                .transitions
                .iter()
                .any(|transition| is_thresholded_score_transition(&transition.condition));
            if !has_thresholded_score_transition {
                return Vec::new();
            }

            let has_on_success = state
                .transitions
                .iter()
                .any(|transition| matches!(transition.condition, TransitionCondition::OnSuccess));
            let has_score_below = state
                .transitions
                .iter()
                .any(|transition| matches!(transition.condition, TransitionCondition::ScoreBelow { .. }));

            let mut violations = Vec::new();
            if has_on_success {
                violations.push(format!(
                    "State '{}' mixes `on_success` with score-based transitions; low-score success paths must be explicit.",
                    state_name
                ));
            }
            if !has_score_below {
                violations.push(format!(
                    "State '{}' uses score-based transitions but has no explicit `score_below` branch for low-score outcomes.",
                    state_name
                ));
            }

            violations
        })
        .collect()
}

pub(super) fn is_thresholded_score_transition(condition: &TransitionCondition) -> bool {
    matches!(
        condition,
        TransitionCondition::ScoreAbove { .. }
            | TransitionCondition::ScoreBelow { .. }
            | TransitionCondition::ScoreBetween { .. }
            | TransitionCondition::ScoreAndConfidenceAbove { .. }
    )
}

/// The UUID that `tool` was given as `name`.
fn uuid_argument(args: &Value, tool: &str, name: &str) -> Result<uuid::Uuid, SealSessionError> {
    args.get(name)
        .and_then(Value::as_str)
        .and_then(|id| uuid::Uuid::parse_str(id).ok())
        .ok_or_else(|| {
            SealSessionError::InvalidArguments(format!("{tool} requires '{name}', a UUID"))
        })
}

/// `tool`'s answer: what was read, or why nothing was.
fn read_answer(
    tool: &str,
    read: Result<Result<Value, &str>, crate::domain::repository::RepositoryError>,
) -> ToolInvocationResult {
    ToolInvocationResult::Direct(match read {
        Ok(Ok(mut answer)) => {
            answer["tool"] = Value::String(tool.to_string());
            answer
        }
        Ok(Err(why)) => serde_json::json!({"tool": tool, "error": why}),
        Err(e) => {
            serde_json::json!({"tool": tool, "error": format!("Failed to read the run: {e}")})
        }
    })
}

/// One page of a workflow run's persisted events, in sequence order, with
/// the paging values that were applied.
#[derive(Debug)]
struct WorkflowLogPage {
    events: Vec<crate::domain::workflow::WorkflowExecutionEventRecord>,
    total: usize,
    limit: usize,
    offset: usize,
    has_more: bool,
}

/// The page size of `aegis.workflow.logs` when the caller names none.
const WORKFLOW_LOG_DEFAULT_LIMIT: usize = 50;
/// The largest page `aegis.workflow.logs` answers.
const WORKFLOW_LOG_MAX_LIMIT: usize = 200;
/// The page size the run's events are counted by.
const WORKFLOW_LOG_COUNT_PAGE: usize = 500;

/// Read the page that `aegis.workflow.logs`'s `limit` (default 50, at most
/// 200) and `offset` (default 0) arguments name of a workflow run's events,
/// in sequence order, with the run's total and whether events follow the
/// page.
async fn read_workflow_log_page(
    repo: &dyn crate::domain::repository::WorkflowExecutionRepository,
    execution_id: crate::domain::execution::ExecutionId,
    args: &Value,
) -> Result<WorkflowLogPage, crate::domain::repository::RepositoryError> {
    let limit: usize = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
        .unwrap_or(WORKFLOW_LOG_DEFAULT_LIMIT)
        .min(WORKFLOW_LOG_MAX_LIMIT);
    let offset: usize = args
        .get("offset")
        .and_then(|v| v.as_u64())
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
        .unwrap_or(0);
    let events = repo
        .find_events_by_execution(execution_id, limit, offset)
        .await?;
    // A page that holds events but is short of the limit ends the trail, so
    // the total is known from it; otherwise the trail is counted.
    let total = if !events.is_empty() && events.len() < limit {
        offset + events.len()
    } else {
        let mut counted = 0;
        loop {
            let read = repo
                .find_events_by_execution(execution_id, WORKFLOW_LOG_COUNT_PAGE, counted)
                .await?
                .len();
            counted += read;
            if read < WORKFLOW_LOG_COUNT_PAGE {
                break counted;
            }
        }
    };
    let has_more = offset.saturating_add(events.len()) < total;
    Ok(WorkflowLogPage {
        events,
        total,
        limit,
        offset,
        has_more,
    })
}

/// Why `execution` failed: the `error` of the last WorkflowExecutionFailed
/// event of its trail. `None` for a run that did not fail, and for one whose
/// trail holds no reason or could not be read, which is logged.
async fn failure_reason(
    repo: &dyn crate::domain::repository::WorkflowExecutionRepository,
    execution: &crate::domain::workflow::WorkflowExecution,
) -> Option<String> {
    if execution.status != crate::domain::execution::ExecutionStatus::Failed {
        return None;
    }
    let mut reason = None;
    let mut offset = 0;
    loop {
        let events = match repo
            .find_events_by_execution(execution.id, WORKFLOW_LOG_COUNT_PAGE, offset)
            .await
        {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(
                    workflow_execution_id = %execution.id,
                    %error,
                    "a failed run's events were not read; its reason may be missing"
                );
                return reason;
            }
        };
        let mut errors = events
            .iter()
            .filter(|event| event.event_type == "WorkflowExecutionFailed")
            .filter_map(|event| event.payload.get("error").and_then(Value::as_str));
        if let Some(error) = errors.next_back() {
            reason = Some(error.to_string());
        }
        if events.len() < WORKFLOW_LOG_COUNT_PAGE {
            return reason;
        }
        offset += WORKFLOW_LOG_COUNT_PAGE;
    }
}

/// `aegis.workflow.run`'s refusal.
fn run_refusal(code: &str, sentence: String) -> ToolInvocationResult {
    ToolInvocationResult::Direct(refusal_answer(code, sentence))
}

/// The answer of a refused `aegis.workflow.run`: its code, its sentence, and
/// whether the same call can succeed later (ADR-173, Update of 2026-12-23,
/// X1).
fn refusal_answer(code: &str, sentence: String) -> Value {
    serde_json::json!({
        "tool": "aegis.workflow.run",
        "code": code,
        "error": sentence,
        "retryable": crate::application::stimulus_router::retryable(code),
    })
}

/// A goal's refusal of `aegis.workflow.run`, with the word it answers as
/// `error` as its code too (ADR-173, Update of 2026-12-23, X1).
fn goal_refusal(refused: ToolInvocationResult) -> ToolInvocationResult {
    match refused {
        ToolInvocationResult::Direct(mut answer) => {
            if let Some(code) = answer["error"].as_str().map(str::to_string) {
                answer["retryable"] =
                    Value::from(crate::application::stimulus_router::retryable(&code));
                answer["code"] = Value::from(code);
            }
            ToolInvocationResult::Direct(answer)
        }
        other => other,
    }
}

/// What an `aegis.workflow.run` call asks for: a workflow by name and
/// version, or an inline spec under `<name>@<sha256>` (AEGIS ADR-173 U1),
/// and the (source, idempotency key) it holds one run under (U3).
pub(super) struct RunDispatch {
    name: String,
    version: Option<String>,
    /// The spec, and its name and version.
    inline: Option<(String, String, String)>,
    key: Option<(String, String)>,
}

impl RunDispatch {
    /// The call's dispatch, or the sentence refusing it.
    fn of(args: &Value, name: &str, version: Option<&str>) -> Result<Self, String> {
        let text = |field: &str| args.get(field).and_then(Value::as_str);
        let inline = match text("spec") {
            None => None,
            Some(_) if version.is_some() => {
                return Err(
                    "`version` cannot be given beside `spec`: an inline spec's version is the sha256 its name carries."
                        .to_string(),
                )
            }
            Some(spec) => {
                let (spec_name, spec_version) =
                    crate::application::stimulus_router::inline_spec(spec, name)
                        .map_err(str::to_string)?;
                Some((
                    spec.to_string(),
                    spec_name.to_string(),
                    spec_version.to_string(),
                ))
            }
        };
        let key = match (text("source"), text("idempotency_key")) {
            (None, None) => None,
            (Some(source), Some(key)) => {
                if source.is_empty()
                    || source.len() > 64
                    || !source
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
                {
                    return Err(
                        "`source` must be 1 to 64 lowercase letters, digits and '-'.".to_string(),
                    );
                }
                if key.is_empty()
                    || key.chars().count()
                        > crate::application::stimulus_router::MAX_IDEMPOTENCY_KEY_LEN
                {
                    return Err("`idempotency_key` must be 1 to 128 characters.".to_string());
                }
                Some((source.to_string(), key.to_string()))
            }
            _ => {
                return Err(
                    "`source` and `idempotency_key` are given together, or neither is.".to_string(),
                )
            }
        };
        Ok(Self {
            name: name.to_string(),
            version: version.map(str::to_string),
            inline,
            key,
        })
    }

    fn needs_inline_specs(&self) -> bool {
        self.inline.is_some() || self.key.is_some()
    }
}

#[cfg(test)]
mod workflow_log_page_tests {
    //! `aegis.workflow.logs` maps its `limit` and `offset` arguments onto the
    //! run's events in sequence order and answers the values it applied, the
    //! run's total and whether more follow.

    use super::read_workflow_log_page;
    use crate::domain::execution::ExecutionId;
    use crate::domain::repository::{RepositoryError, WorkflowExecutionRepository};
    use crate::domain::tenant::TenantId;
    use crate::domain::workflow::{WorkflowExecution, WorkflowExecutionEventRecord, WorkflowId};
    use serde_json::json;

    /// A run's event trail of `events` events, sequences 1 to `events`; the
    /// repository pages it as the Postgres query does.
    /// The run itself is the second field, for a test that reads it.
    pub(super) struct Trail(
        pub(super) Vec<WorkflowExecutionEventRecord>,
        pub(super) Option<WorkflowExecution>,
    );

    impl Trail {
        pub(super) fn of(events: i64) -> Self {
            Self(
                (1..=events)
                    .map(|sequence| WorkflowExecutionEventRecord {
                        sequence,
                        event_type: "WorkflowStateEntered".to_string(),
                        state_name: None,
                        iteration_number: None,
                        payload: json!({}),
                        recorded_at: chrono::Utc::now(),
                    })
                    .collect(),
                None,
            )
        }
    }

    #[async_trait::async_trait]
    impl WorkflowExecutionRepository for Trail {
        async fn add_running_state(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _execution_id: crate::domain::execution::ExecutionId,
            _state: &crate::domain::workflow::StateName,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            Ok(())
        }

        async fn remove_running_state(
            &self,
            _tenant_id: &crate::domain::tenant::TenantId,
            _execution_id: crate::domain::execution::ExecutionId,
            _state: &crate::domain::workflow::StateName,
        ) -> Result<(), crate::domain::repository::RepositoryError> {
            Ok(())
        }
        async fn save_for_tenant(
            &self,
            _: &TenantId,
            _: &WorkflowExecution,
        ) -> Result<(), RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn find_by_id_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> Result<Option<WorkflowExecution>, RepositoryError> {
            Ok(self.1.clone())
        }
        async fn find_active_for_tenant(
            &self,
            _: &TenantId,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn find_by_workflow_for_tenant(
            &self,
            _: &TenantId,
            _: WorkflowId,
            _: usize,
            _: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn list_paginated_for_tenant(
            &self,
            _: &TenantId,
            _: usize,
            _: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn list_paginated_all(
            &self,
            _: usize,
            _: usize,
        ) -> Result<Vec<WorkflowExecution>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn count_by_workflow_for_tenant(
            &self,
            _: &TenantId,
            _: WorkflowId,
        ) -> Result<i64, RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn update_temporal_linkage_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
            _: &str,
            _: &str,
        ) -> Result<(), RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn append_event(
            &self,
            _: ExecutionId,
            _: i64,
            _: String,
            _: serde_json::Value,
            _: Option<u8>,
        ) -> Result<(), RepositoryError> {
            unreachable!("not read by the logs page")
        }
        async fn find_events_by_execution(
            &self,
            _: ExecutionId,
            limit: usize,
            offset: usize,
        ) -> Result<Vec<WorkflowExecutionEventRecord>, RepositoryError> {
            Ok(self.0.iter().skip(offset).take(limit).cloned().collect())
        }
        async fn find_tenant_id_by_execution(
            &self,
            _: ExecutionId,
        ) -> Result<Option<TenantId>, RepositoryError> {
            unreachable!("not read by the logs page")
        }
    }

    fn sequences(page: &super::WorkflowLogPage) -> Vec<i64> {
        page.events.iter().map(|event| event.sequence).collect()
    }

    #[tokio::test]
    async fn limit_one_answers_one_event_and_says_more_follow() {
        let args = json!({"execution_id": ExecutionId::new().to_string(), "limit": 1});
        let page = read_workflow_log_page(&Trail::of(7), ExecutionId::new(), &args)
            .await
            .unwrap();
        println!("aegis.workflow.logs limit 1 over seven events answered {page:?}");
        assert_eq!(sequences(&page), vec![1], "one event, the first");
        assert_eq!(page.limit, 1, "the limit applied is echoed");
        assert_eq!(page.offset, 0);
        assert_eq!(page.total, 7, "the run's total, not the page's length");
        assert!(page.has_more, "six more events follow");
    }

    #[tokio::test]
    async fn offset_five_answers_the_events_from_sequence_six() {
        let args = json!({"execution_id": ExecutionId::new().to_string(), "offset": 5});
        let page = read_workflow_log_page(&Trail::of(7), ExecutionId::new(), &args)
            .await
            .unwrap();
        println!("aegis.workflow.logs offset 5 over seven events answered {page:?}");
        assert_eq!(sequences(&page), vec![6, 7]);
        assert_eq!(page.offset, 5);
        assert_eq!(page.total, 7);
        assert!(!page.has_more, "the last event is in the page");
    }

    #[tokio::test]
    async fn no_limit_answers_fifty_and_a_larger_limit_is_bounded_at_two_hundred() {
        let trail = Trail::of(250);
        let page = read_workflow_log_page(&trail, ExecutionId::new(), &json!({}))
            .await
            .unwrap();
        assert_eq!(page.limit, 50, "the default limit");
        assert_eq!(page.events.len(), 50);
        assert_eq!(page.total, 250);
        assert!(page.has_more);

        let page = read_workflow_log_page(&trail, ExecutionId::new(), &json!({"limit": 500}))
            .await
            .unwrap();
        assert_eq!(page.limit, 200, "the limit is bounded at 200");
        assert_eq!(page.events.len(), 200);
        assert!(page.has_more);
    }
}

/// What a call of `aegis.workflow.signal` made by an agent or a run is told
/// (AEGIS ADR-141 CLAUSE-1158).
pub(super) const A_PERSON_ANSWERS: &str =
    "This step waits for a person, and a person must answer it: in Zaru, in the CLI or from \
     their own MCP client. An agent or a workflow run cannot answer it. The step stays open.";

/// The answer of an `aegis.workflow.signal` that sent nothing, and why.
pub(super) fn gate_left_open(sentence: &str) -> ToolInvocationResult {
    ToolInvocationResult::Direct(serde_json::json!({
        "tool": "aegis.workflow.signal",
        "signalled": false,
        "error": sentence
    }))
}

/// Who answers a gate through `aegis.workflow.signal`: a person's sub, or a
/// service account's client id; `None` when the call acts for nobody.
fn signal_answerer(identity: Option<&crate::domain::iam::UserIdentity>) -> Option<String> {
    identity.map(|identity| match &identity.identity_kind {
        crate::domain::iam::IdentityKind::ServiceAccount { client_id } => client_id.clone(),
        _ => identity.sub.clone(),
    })
}

/// `aegis.workflow.run`'s start: its run bound to the goal it is started
/// for (Zaru ADR-0028 W49b (3)), and an input naming an attached file
/// filled from the run's only attachment, or the run refused before any
/// execution exists (AEGIS ADR-143 S7a, S7b).
#[cfg(test)]
mod workflow_run_tests {
    use super::*;
    use crate::application::ports::WorkflowExecutionControlPort;
    use crate::application::start_workflow_execution::{
        StartWorkflowExecutionRequest, StartedWorkflowExecution,
    };
    use crate::domain::agent::AgentId;
    use crate::domain::events::ExecutionEvent;
    use crate::domain::execution::{Execution, ExecutionId, Iteration};
    use crate::domain::goal::{GoalId, GoalRepository, GoalState};
    use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity, ZaruTier};
    use crate::domain::node_config::GoalsConfig;
    use crate::domain::security_context::SecurityContext;
    use crate::domain::workflow::{StateKind, WorkflowExecution};
    use crate::infrastructure::event_bus::DomainEvent;
    use crate::infrastructure::repositories::postgres_goal::InMemoryGoalRepository;
    use crate::infrastructure::repositories::{
        InMemoryAgentRepository, InMemoryVolumeRepository, InMemoryWorkflowRepository,
    };
    use crate::infrastructure::seal::session_repository::InMemorySealSessionRepository;
    use crate::infrastructure::storage::LocalHostStorageProvider;
    use futures::Stream;
    use serde_json::json;
    use std::collections::HashMap;
    use std::pin::Pin;
    use std::sync::Mutex as StdMutex;

    const OWNER: &str = "1a2b0000-workflow-run-owner";

    const TRANSCRIBE_AUDIO: &str =
        include_str!("../../../../../cli/templates/workflows/transcribe-audio.yaml");

    fn attachment(name: &str, mime_type: &str) -> Value {
        json!({
            "volume_id": uuid::Uuid::new_v4().to_string(),
            "path": format!("uploads/{name}"),
            "name": name,
            "mime_type": mime_type,
            "size": 2_525_169,
        })
    }

    fn identity(sub: &str) -> UserIdentity {
        UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: TenantId::for_consumer_user(sub).unwrap(),
            },
        }
    }

    fn scope(sub: &str) -> TenantScope {
        TenantScope::new(
            TenantId::for_consumer_user(sub).unwrap(),
            identity(sub).identity_kind,
        )
    }

    fn zaru_free() -> SecurityContext {
        SecurityContext {
            name: "zaru-free".to_string(),
            description: "consumer".to_string(),
            capabilities: vec![],
            deny_list: vec![],
            metadata: crate::domain::security_context::SecurityContextMetadata {
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                version: 1,
            },
        }
    }

    /// No agent execution is started by `aegis.workflow.run`.
    struct NoExecutions;

    #[async_trait::async_trait]
    impl ExecutionService for NoExecutions {
        async fn start_execution(
            &self,
            _: AgentId,
            _: ExecutionInput,
            _: String,
            _: Option<&UserIdentity>,
        ) -> anyhow::Result<ExecutionId> {
            anyhow::bail!("not exercised")
        }
        async fn start_execution_with_id(
            &self,
            _: ExecutionId,
            _: AgentId,
            _: ExecutionInput,
            _: String,
            _: Option<&UserIdentity>,
        ) -> anyhow::Result<ExecutionId> {
            anyhow::bail!("not exercised")
        }
        async fn start_child_execution(
            &self,
            _: AgentId,
            _: ExecutionInput,
            _: ExecutionId,
        ) -> anyhow::Result<ExecutionId> {
            anyhow::bail!("not exercised")
        }
        async fn get_execution_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> anyhow::Result<Execution> {
            anyhow::bail!("Execution not found")
        }
        async fn get_execution_unscoped(&self, _: ExecutionId) -> anyhow::Result<Execution> {
            anyhow::bail!("Execution not found")
        }
        async fn get_iterations_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> anyhow::Result<Vec<Iteration>> {
            anyhow::bail!("not exercised")
        }
        async fn cancel_execution_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not exercised")
        }
        async fn stream_execution(
            &self,
            _: ExecutionId,
        ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ExecutionEvent>> + Send>>>
        {
            anyhow::bail!("not exercised")
        }
        async fn stream_agent_events(
            &self,
            _: AgentId,
        ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<DomainEvent>> + Send>>>
        {
            anyhow::bail!("not exercised")
        }
        async fn list_executions_for_tenant(
            &self,
            _: &TenantId,
            _: Option<AgentId>,
            _: Option<crate::domain::workflow::WorkflowId>,
            _: usize,
            _: usize,
        ) -> anyhow::Result<Vec<Execution>> {
            Ok(vec![])
        }
        async fn delete_execution_for_tenant(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not exercised")
        }
        async fn record_llm_interaction(
            &self,
            _: ExecutionId,
            _: u8,
            _: crate::domain::execution::LlmInteraction,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not exercised")
        }
        async fn store_iteration_trajectory(
            &self,
            _: ExecutionId,
            _: u8,
            _: Vec<crate::domain::execution::TrajectoryStep>,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not exercised")
        }
    }

    /// Records each workflow cancel, as the daemon's port would request it.
    #[derive(Default)]
    struct WorkflowControl {
        cancels: StdMutex<Vec<ExecutionId>>,
    }

    #[async_trait::async_trait]
    impl WorkflowExecutionControlPort for WorkflowControl {
        async fn cancel_workflow_execution(
            &self,
            _: &TenantId,
            execution_id: ExecutionId,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            self.cancels.lock().unwrap().push(execution_id);
            Ok(())
        }
        async fn signal_workflow_execution(
            &self,
            _: &TenantId,
            _: ExecutionId,
            _: &str,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Err("not exercised".into())
        }
        async fn remove_workflow_execution(
            &self,
            _: &TenantId,
            _: ExecutionId,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Err("not exercised".into())
        }
    }

    /// Starts a workflow execution as the use case would, keeping each
    /// request; a request it keeps is an execution created.
    #[derive(Default)]
    struct Starts {
        requests: StdMutex<Vec<StartWorkflowExecutionRequest>>,
        /// What every start fails with, when set.
        fail: StdMutex<Option<String>>,
        /// The rate limit every start is refused by, when set.
        limited: StdMutex<Option<crate::domain::rate_limit::RateLimitExceeded>>,
        /// The typed failure of every start, when set.
        broken: StdMutex<Option<fn() -> anyhow::Error>>,
    }

    #[async_trait::async_trait]
    impl crate::application::start_workflow_execution::StartWorkflowExecutionUseCase for Starts {
        async fn start_execution_for_tenant(
            &self,
            _: &TenantId,
            request: StartWorkflowExecutionRequest,
            _: Option<&UserIdentity>,
        ) -> anyhow::Result<StartedWorkflowExecution> {
            if let Some(limit) = self.limited.lock().unwrap().clone() {
                return Err(limit.into());
            }
            if let Some(reason) = self.fail.lock().unwrap().clone() {
                anyhow::bail!(reason);
            }
            if let Some(error) = *self.broken.lock().unwrap() {
                return Err(error());
            }
            let workflow_id = request.workflow_id.clone();
            let workflow = format!(
                "{}@{}",
                request.workflow_id,
                request.version.as_deref().unwrap_or("1.0.0")
            );
            self.requests.lock().unwrap().push(request);
            Ok(StartedWorkflowExecution {
                execution_id: ExecutionId::new().to_string(),
                workflow_id,
                workflow,
                temporal_run_id: "run".to_string(),
                status: "running".to_string(),
                started_at: chrono::Utc::now(),
            })
        }
    }

    struct NoOpPublisher;

    #[async_trait::async_trait]
    impl crate::domain::fsal::EventPublisher for NoOpPublisher {
        async fn publish_storage_event(&self, _event: crate::domain::events::StorageEvent) {}
    }

    /// The id the ephemeral version registered here answers.
    const EPHEMERAL_ID: &str = "7c1b6d1e-6a43-4f35-9d6e-0f6b6f4d2a11";

    /// A registration the mock saw: tenant, name, version, sha256 and registrant.
    type Registered = (TenantId, String, String, String, String);

    /// Registers nothing real: records each inline spec and who sent it, and
    /// answers its version, or the refusal it is told to give.
    #[derive(Default)]
    struct Ephemeral {
        registered: StdMutex<Vec<Registered>>,
        refuse: StdMutex<Option<EphemeralRefusal>>,
    }

    #[async_trait::async_trait]
    impl EphemeralWorkflowVersions for Ephemeral {
        async fn register_ephemeral(
            &self,
            tenant: &TenantId,
            person: &UserIdentity,
            spec: &str,
            name: &str,
            version: &str,
        ) -> Result<EphemeralVersion, EphemeralRefusal> {
            if let Some(refusal) = self.refuse.lock().unwrap().clone() {
                return Err(refusal);
            }
            self.registered.lock().unwrap().push((
                tenant.clone(),
                person.sub.clone(),
                spec.to_string(),
                name.to_string(),
                version.to_string(),
            ));
            Ok(EphemeralVersion {
                workflow_id: EPHEMERAL_ID.to_string(),
                name: name.to_string(),
                version: version.to_string(),
            })
        }
    }

    struct Harness {
        service: ToolInvocationService,
        workflows: Arc<WorkflowControl>,
        starts: Arc<Starts>,
        goals: Arc<InMemoryGoalRepository>,
        workflow_repository: Arc<InMemoryWorkflowRepository>,
        ephemeral: Arc<Ephemeral>,
        receipts: Arc<InMemoryStimulusReceipts>,
    }

    fn harness() -> Harness {
        let router = Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers()));
        let storage_root =
            std::env::temp_dir().join(format!("aegis-workflow-run-{}", uuid::Uuid::new_v4()));
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(&storage_root).unwrap()),
            Arc::new(InMemoryVolumeRepository::new()),
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoOpPublisher),
        ));
        let event_bus = Arc::new(EventBus::new(256));
        let workflows = Arc::new(WorkflowControl::default());
        let starts = Arc::new(Starts::default());
        let goals = Arc::new(InMemoryGoalRepository::new());
        let workflow_repository = Arc::new(InMemoryWorkflowRepository::new());
        let ephemeral = Arc::new(Ephemeral::default());
        let receipts = Arc::new(InMemoryStimulusReceipts::default());
        let goal_service = Arc::new(crate::application::goal_service::GoalService::new(
            goals.clone(),
            event_bus.clone(),
            GoalsConfig::default(),
        ));
        let service = ToolInvocationService::new(
            Arc::new(InMemorySealSessionRepository::new()),
            Arc::new(
                crate::infrastructure::security_context::InMemorySecurityContextRepository::new(),
            ),
            Arc::new(SealMiddleware::new()),
            router,
            fsal,
            NfsVolumeRegistry::new(),
            Arc::new(InMemoryAgentRepository::new()),
            Arc::new(NoExecutions),
            Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
            event_bus,
            None,
        )
        .with_goals(goal_service)
        .with_workflow_execution_control(workflows.clone())
        .with_workflow_execution(starts.clone())
        .with_workflow_repository(workflow_repository.clone())
        .with_inline_specs(
            ephemeral.clone(),
            receipts.clone(),
            Some("https://myzaru.com".to_string()),
        );
        Harness {
            service,
            workflows,
            starts,
            goals,
            workflow_repository,
            ephemeral,
            receipts,
        }
    }

    fn direct(result: ToolInvocationResult) -> Value {
        match result {
            ToolInvocationResult::Direct(v) => v,
            other => panic!("answers directly, not {other:?}"),
        }
    }

    impl Harness {
        async fn goal_create(&self) -> GoalId {
            let answer = direct(
                self.service
                    .invoke_aegis_goal_create_tool(
                        &json!({
                            "statement": "Transcribe the recording.",
                            "client_ref": "conversation-1",
                            "channel": "web",
                        }),
                        Some(&identity(OWNER)),
                        &scope(OWNER),
                    )
                    .await
                    .unwrap(),
            );
            GoalId::from_string(answer["goal_id"].as_str().unwrap()).unwrap()
        }

        async fn workflow_run(&self, mut args: Value) -> Value {
            direct(
                self.service
                    .invoke_aegis_workflow_run_tool(
                        &mut args,
                        &zaru_free(),
                        Some(&identity(OWNER)),
                        &scope(OWNER),
                    )
                    .await
                    .unwrap(),
            )
        }

        fn created(&self) -> usize {
            self.starts.requests.lock().unwrap().len()
        }

        /// `aegis.workflow.run` as a workload's attested session calls it.
        async fn workload_run(
            &self,
            mut args: Value,
            initiator: &crate::domain::workload_identity_exchange::WorkloadInitiator,
            workload: &UserIdentity,
        ) -> Value {
            let mut scope = TenantScope::new(TenantId::consumer(), workload.identity_kind.clone());
            scope.workload = Some(initiator.clone());
            direct(
                self.service
                    .invoke_aegis_workflow_run_tool(&mut args, &zaru_free(), Some(workload), &scope)
                    .await
                    .unwrap(),
            )
        }

        /// The built-in `transcribe-audio`, as its template reads, visible
        /// to the caller.
        async fn with_transcribe_audio(&self) -> Workflow {
            let workflow =
                WorkflowParser::parse_yaml(TRANSCRIBE_AUDIO).expect("the template parses");
            crate::domain::repository::WorkflowRepository::save_for_tenant(
                self.workflow_repository.as_ref(),
                &TenantId::for_consumer_user(OWNER).unwrap(),
                &workflow,
            )
            .await
            .unwrap();
            workflow
        }

        async fn goal_cancel(&self, goal_id: GoalId) -> Value {
            direct(
                self.service
                    .invoke_aegis_goal_cancel_tool(
                        &json!({"goal_id": goal_id.to_string(), "reason": "Stopped by you"}),
                        &zaru_free(),
                        Some(&identity(OWNER)),
                        &scope(OWNER),
                    )
                    .await
                    .unwrap(),
            )
        }
    }

    /// zaru ITEM-1982: a run's status answers its steps, and a run that has
    /// entered no state yet answers none of them.
    #[tokio::test]
    async fn a_runs_status_answers_its_steps() {
        use crate::domain::repository::WorkflowExecutionRepository;

        let workflow = WorkflowParser::parse_yaml(TRANSCRIBE_AUDIO).unwrap();
        let run = crate::domain::workflow::WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            json!({}),
            "zaru-free".to_string(),
        );
        let runs = crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository::new();
        runs.save_for_tenant(&TenantId::for_consumer_user(OWNER).unwrap(), &run)
            .await
            .unwrap();
        let service = harness()
            .service
            .with_workflow_execution_repo(Arc::new(runs));

        let mut args = json!({ "execution_id": run.id.to_string() });
        let answer = service
            .invoke_aegis_workflow_status_tool(&mut args, &scope(OWNER))
            .await
            .unwrap();
        let answer = direct(answer);
        assert_eq!(answer["execution"]["steps"], json!([]), "{answer}");
    }

    /// A global built-in workflow, `transcribe-audio` as its template
    /// reads, saved under the system tenant as the daemon's boot saves it.
    async fn with_the_transcribe_audio_built_in(h: &Harness) -> Workflow {
        let mut workflow =
            WorkflowParser::parse_yaml(TRANSCRIBE_AUDIO).expect("the template parses");
        workflow.scope = crate::domain::workflow::WorkflowScope::Global;
        crate::domain::repository::WorkflowRepository::save_for_tenant(
            h.workflow_repository.as_ref(),
            &TenantId::system(),
            &workflow,
        )
        .await
        .unwrap();
        workflow
    }

    async fn export(h: &Harness, name: &str) -> Value {
        direct(
            h.service
                .invoke_aegis_workflow_export_tool(&mut json!({ "name": name }), &scope(OWNER))
                .await
                .expect("aegis.workflow.export answers"),
        )
    }

    /// A built-in workflow aegis.workflow.list lists is exported by name
    /// and by id: the export resolves over the set the caller sees.
    #[tokio::test]
    async fn a_built_in_workflow_is_exported_by_name_and_by_id() {
        let h = harness();
        let workflow = with_the_transcribe_audio_built_in(&h).await;
        let mut complaints = Vec::new();
        for name in [workflow.metadata.name.clone(), workflow.id.0.to_string()] {
            let answer = export(&h, &name).await;
            if answer.get("name").and_then(Value::as_str) != Some(workflow.metadata.name.as_str()) {
                complaints.push(format!("export of {name} answered {answer}"));
            }
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }

    /// W49b (3): a run `aegis.workflow.run` starts with a `goal_id` is bound
    /// to that goal, as `aegis.workflow.generate` binds its run, so the
    /// goal's cancel reaches it.
    #[tokio::test]
    async fn workflow_run_with_a_goal_binds_its_run_and_goal_cancel_then_cancels_it() {
        let h = harness();
        let goal = h.goal_create().await;

        let started = h
            .workflow_run(json!({
                "name": "email-outreach",
                "input": {"target": "queued"},
                "goal_id": goal.to_string(),
            }))
            .await;
        assert_eq!(started["status"], "started", "{started}");
        assert_eq!(h.starts.requests.lock().unwrap().len(), 1);
        let run = ExecutionId::from_string(started["execution_id"].as_str().unwrap()).unwrap();

        let bound = h.goals.list_bound(goal).await.unwrap();
        println!("the goal's bound executions after aegis.workflow.run: {bound:?}");
        assert_eq!(
            bound.iter().map(|b| b.execution_id).collect::<Vec<_>>(),
            vec![run],
            "aegis.workflow.run did not bind its run to the goal it was started for"
        );

        let answer = h.goal_cancel(goal).await;
        println!("aegis.goal.cancel answered: {answer}");
        assert_eq!(answer["state"], "cancelled", "{answer}");
        assert_eq!(
            *h.workflows.cancels.lock().unwrap(),
            vec![run],
            "aegis.goal.cancel did not cancel the run aegis.workflow.run started for the goal"
        );
        let goal_row = h.goals.find_goal(goal).await.unwrap().unwrap();
        assert_eq!(goal_row.state, GoalState::Cancelled);
    }

    /// zaru ITEM-737: a failed run's status answers why it failed, wherever
    /// in its trail the reason is, and any other run's answers no error.
    /// Carbon Forge records its pipeline runs from this answer.
    #[tokio::test]
    async fn a_failed_runs_status_answers_why_it_failed() {
        use super::workflow_log_page_tests::Trail;
        use crate::domain::execution::ExecutionStatus;

        let workflow = WorkflowParser::parse_yaml(TRANSCRIBE_AUDIO).unwrap();
        let why = "State TEST failed: the step exited 1";
        for (status, answered) in [
            (ExecutionStatus::Failed, json!(why)),
            (ExecutionStatus::Completed, Value::Null),
        ] {
            let mut run = WorkflowExecution::new(
                &workflow,
                ExecutionId::new(),
                json!({}),
                "zaru-free".to_string(),
            );
            run.status = status;
            let id = run.id.to_string();
            let mut trail = Trail::of(501);
            trail.0[500].event_type = "WorkflowExecutionFailed".to_string();
            trail.0[500].payload = json!({ "error": why });
            trail.1 = Some(run);
            let service = harness()
                .service
                .with_workflow_execution_repo(Arc::new(trail));

            let mut args = json!({ "execution_id": id });
            let answer = service
                .invoke_aegis_workflow_status_tool(&mut args, &scope(OWNER))
                .await
                .unwrap();
            let answer = direct(answer);
            assert_eq!(answer["execution"]["error"], answered, "{answer}");
            assert!(answer.get("error").is_none(), "{answer}");
        }
    }

    /// S7a: `audio_path` left out, with exactly one attachment, names that
    /// attachment, so the step's command reads `/input/<its name>`.
    #[tokio::test]
    async fn transcribe_audio_with_one_attachment_and_no_audio_path_renders_input_that_name() {
        let h = harness();
        let workflow = h.with_transcribe_audio().await;

        let started = h
            .workflow_run(json!({
                "name": "transcribe-audio",
                "input": {},
                "attachments": [attachment("DIALOGUE.ogg", "audio/ogg")],
            }))
            .await;
        assert_eq!(started["status"], "started", "{started}");
        assert_eq!(h.created(), 1);

        let input = h.starts.requests.lock().unwrap()[0].input.clone();
        let command = workflow
            .spec
            .states
            .values()
            .find_map(|state| match &state.kind {
                StateKind::ContainerRun { command, .. } => Some(command.clone()),
                _ => None,
            })
            .expect("transcribe-audio has its model step");
        let mut worker = handlebars::Handlebars::new();
        crate::worker_templates::register_worker_helpers(&mut worker);
        let rendered: Vec<String> = command
            .iter()
            .map(|arg| {
                worker
                    .render_template(arg, &json!({ "input": input }))
                    .unwrap()
            })
            .collect();
        println!("the step's command renders as {rendered:?}");
        assert_eq!(
            rendered[1], "/input/DIALOGUE.ogg",
            "the run's only attachment is not the file the step reads: {input}"
        );
    }

    /// S7b: several attachments and no `audio_path` is refused at the
    /// start, before any execution, with one sentence naming the files.
    #[tokio::test]
    async fn transcribe_audio_with_two_attachments_and_no_audio_path_is_refused_before_any_execution(
    ) {
        let h = harness();
        h.with_transcribe_audio().await;

        let answer = h
            .workflow_run(json!({
                "name": "transcribe-audio",
                "input": {},
                "attachments": [
                    attachment("DIALOGUE.ogg", "audio/ogg"),
                    attachment("notes.wav", "audio/wav"),
                ],
            }))
            .await;
        println!("aegis.workflow.run answered: {answer}");
        assert_eq!(
            answer["error"],
            "This run reads one recording and several files are attached (DIALOGUE.ogg, notes.wav); name the one to transcribe in audio_path.",
            "{answer}"
        );
        assert!(answer.get("execution_id").is_none(), "{answer}");
        assert_eq!(h.created(), 0, "an execution was created for a refused run");
    }

    /// S7b: an `audio_path` naming no attached file is refused at the
    /// start, before any execution, with one sentence naming the files.
    #[tokio::test]
    async fn transcribe_audio_naming_no_attached_file_is_refused_before_any_execution() {
        let h = harness();
        h.with_transcribe_audio().await;

        let answer = h
            .workflow_run(json!({
                "name": "transcribe-audio",
                "input": {"audio_path": "recording.ogg"},
                "attachments": [attachment("DIALOGUE.ogg", "audio/ogg")],
            }))
            .await;
        println!("aegis.workflow.run answered: {answer}");
        assert_eq!(
            answer["error"],
            "No attached file is named 'recording.ogg'; the attached files are: DIALOGUE.ogg.",
            "{answer}"
        );
        assert!(answer.get("execution_id").is_none(), "{answer}");
        assert_eq!(h.created(), 0, "an execution was created for a refused run");
    }

    // AEGIS ADR-173, Update of 2026-12-20 (U1 to U4; DEC-173 clauses 9 to
    // 12): an inline spec on `aegis.workflow.run`, where Carbon Forge
    // dispatches over its attested session.

    use crate::application::stimulus_router::{
        EphemeralRefusal, EphemeralVersion, EphemeralWorkflowVersions, InMemoryStimulusReceipts,
        ReceiptKey, StimulusReceipts, MAX_SPEC_BYTES,
    };

    const SHA: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
    const SPEC: &str = "{\"kind\":\"Workflow\",\"metadata\":{\"name\":\"ci\"}}";

    fn inline(key: &str) -> Value {
        json!({
            "spec": SPEC,
            "name": format!("repos/site/ci@{SHA}"),
            "source": "carbon-forge",
            "idempotency_key": key,
            "input": {"trees": {"site": "tree-1"}},
        })
    }

    fn a_workload() -> (
        crate::domain::workload_identity_exchange::WorkloadInitiator,
        UserIdentity,
    ) {
        let initiator = crate::domain::workload_identity_exchange::WorkloadInitiator {
            binding: crate::domain::workload_identity_exchange::MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 2,
            },
            issuer: uuid::Uuid::new_v4(),
            src: json!({"lane": "w-api/inline-spec"}),
        };
        let sub = initiator.subject(&TenantId::consumer());
        let identity = initiator.identity(&sub, &TenantId::consumer());
        (initiator, identity)
    }

    /// U1, U4: `{spec, name}` registers the spec as the version its name
    /// gives, starts that version by its id, and answers the version and
    /// the run's page.
    #[tokio::test]
    async fn an_inline_spec_registers_its_version_starts_it_and_answers_it() {
        let h = harness();
        let answer = h.workflow_run(inline("k1")).await;
        assert_eq!(answer["status"], "started", "{answer}");
        assert_eq!(
            answer["workflow"],
            format!("repos/site/ci@{SHA}"),
            "{answer}"
        );
        let execution = answer["execution_id"].as_str().expect("an execution");
        assert_eq!(
            answer["html_url"],
            format!("https://myzaru.com/dashboard/executions/{execution}?type=workflow"),
            "{answer}"
        );
        let registered = h.ephemeral.registered.lock().unwrap().clone();
        assert_eq!(
            registered,
            vec![(
                TenantId::for_consumer_user(OWNER).unwrap(),
                OWNER.to_string(),
                SPEC.to_string(),
                "repos/site/ci".to_string(),
                SHA.to_string(),
            )]
        );
        let requests = h.starts.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].workflow_id, EPHEMERAL_ID);
        assert_eq!(requests[0].version, None);
        assert_eq!(requests[0].input["trees"], json!({"site": "tree-1"}));
    }

    /// D6: `aegis.workflow.list` leaves an inline spec's version out, and
    /// answers it marked `ephemeral: true` to a caller that asks for it.
    #[tokio::test]
    async fn the_workflow_list_shows_an_inline_specs_version_only_when_asked() {
        use crate::domain::repository::{EphemeralWorkflowVersion, WorkflowRepository};

        let h = harness();
        let tenant = TenantId::for_consumer_user(OWNER).unwrap();
        let mut workflow = WorkflowParser::parse_yaml(TRANSCRIBE_AUDIO).unwrap();
        workflow.metadata.name = "repos/site/ci".to_string();
        workflow.metadata.version = Some(SHA.to_string());
        workflow.tenant_id = tenant.clone();
        h.workflow_repository
            .save_ephemeral_for_tenant(
                &tenant,
                &EphemeralWorkflowVersion {
                    workflow,
                    source: SPEC.to_string(),
                    content_sha256: SHA.to_string(),
                    registered_by: OWNER.to_string(),
                },
            )
            .await
            .unwrap();

        for (mut args, listed) in [
            (json!({}), 0),
            (json!({ "include_ephemeral": false }), 0),
            (json!({ "include_ephemeral": true }), 1),
            (json!({ "include_ephemeral": true, "scope": "visible" }), 1),
            (json!({ "include_ephemeral": true, "scope": "global" }), 0),
        ] {
            let asked = args.to_string();
            let answer = direct(
                h.service
                    .invoke_aegis_workflow_list_tool(&mut args, &scope(OWNER))
                    .await
                    .unwrap(),
            );
            assert_eq!(answer["count"], listed, "{asked}: {answer}");
            for row in answer["workflows"].as_array().unwrap() {
                assert_eq!(row["ephemeral"], true, "{asked}: {row}");
                assert_eq!(row["version"], SHA, "{asked}: {row}");
            }
        }
    }

    /// U4: a run by name answers the version it started and its page.
    #[tokio::test]
    async fn a_named_run_answers_its_version_and_page() {
        let h = harness();
        let answer = h
            .workflow_run(json!({"name": "email-outreach", "version": "1.2.0"}))
            .await;
        assert_eq!(answer["workflow"], "email-outreach@1.2.0", "{answer}");
        assert!(answer["html_url"]
            .as_str()
            .is_some_and(|url| url.starts_with("https://myzaru.com/dashboard/executions/")));
        assert!(h.ephemeral.registered.lock().unwrap().is_empty());
    }

    /// U1: `version` beside `spec`, a name without its sha256, an empty
    /// spec and one over 256 KiB are refused; nothing is registered or
    /// started.
    #[tokio::test]
    async fn a_malformed_inline_spec_is_refused_before_anything_starts() {
        let h = harness();
        let calls = [
            json!({"spec": SPEC, "name": format!("repos/site/ci@{SHA}"), "version": "1.0.0"}),
            json!({"spec": SPEC, "name": "repos/site/ci"}),
            json!({"spec": SPEC, "name": format!("repos/site/ci@{}", SHA.to_uppercase())}),
            json!({"spec": SPEC, "name": format!("repos/site/ci@{}", &SHA[1..])}),
            json!({"spec": SPEC, "name": format!("@{SHA}")}),
            json!({"spec": "", "name": format!("repos/site/ci@{SHA}")}),
            json!({"spec": "x".repeat(MAX_SPEC_BYTES + 1), "name": format!("repos/site/ci@{SHA}")}),
        ];
        for (i, args) in calls.into_iter().enumerate() {
            let answer = h.workflow_run(args).await;
            assert_eq!(answer["code"], "invalid_run", "case {i}: {answer}");
            assert_eq!(answer["retryable"], false, "case {i}: {answer}");
            assert!(answer["error"].is_string(), "case {i}: {answer}");
            assert!(answer.get("execution_id").is_none(), "case {i}: {answer}");
        }
        assert!(h.ephemeral.registered.lock().unwrap().is_empty());
        assert_eq!(h.created(), 0);
    }

    /// U1 (D2, D3, D5): the registration's refusals answer their code and
    /// sentence, and start nothing.
    #[tokio::test]
    async fn the_registrations_refusals_answer_their_sentences_and_start_nothing() {
        let h = harness();
        let cases = [
            (
                EphemeralRefusal::Invalid("missing field `spec` at line 1 column 41".to_string()),
                "invalid_spec",
                "missing field `spec` at line 1 column 41".to_string(),
            ),
            (
                EphemeralRefusal::Conflict {
                    name: "repos/site/ci".to_string(),
                    version: SHA.to_string(),
                },
                "ephemeral_version_conflict",
                format!(
                    "The workflow version 'repos/site/ci@{SHA}' is already registered with other bytes; an ephemeral version never changes."
                ),
            ),
            (
                EphemeralRefusal::NameTaken {
                    name: "repos/site/ci".to_string(),
                },
                "name_taken",
                "The name 'repos/site/ci' belongs to a registered workflow; an inline spec cannot run under it."
                    .to_string(),
            ),
            // ITEM-1495: the registry's failure is named, never "Send it
            // again" alone.
            (
                EphemeralRefusal::Unavailable(
                    "Failed to register workflow with Temporal worker: 500 Internal Server Error"
                        .to_string(),
                ),
                "registry_unavailable",
                "The stimulus was not accepted: its workflow version could not be registered: Failed to register workflow with Temporal worker: 500 Internal Server Error"
                    .to_string(),
            ),
            // zaru ITEM-1342: a worker that read the definition and refused
            // it is no worker that could not be reached.
            (
                EphemeralRefusal::Rejected(
                    "Failed to register workflow with Temporal worker: 400 Bad Request".to_string(),
                ),
                "definition_rejected",
                "The stimulus was not accepted: the workflow engine refused its workflow's definition: Failed to register workflow with Temporal worker: 400 Bad Request"
                    .to_string(),
            ),
        ];
        for (i, (refusal, code, sentence)) in cases.into_iter().enumerate() {
            *h.ephemeral.refuse.lock().unwrap() = Some(refusal);
            let answer = h.workflow_run(inline(&format!("k{i}"))).await;
            assert_eq!(answer["code"], code, "case {i}: {answer}");
            assert_eq!(answer["error"], sentence, "case {i}: {answer}");
            // Only a registry that could not be reached can pass by itself.
            let passes = code == "registry_unavailable";
            assert_eq!(answer["retryable"], passes, "case {i}: {answer}");
        }
        assert_eq!(h.created(), 0);
    }

    /// U2: under a workload's session the version is registered for the
    /// workload, and its run records the workload; no person is mapped.
    #[tokio::test]
    async fn an_inline_spec_under_a_workload_registers_and_runs_as_the_workload() {
        let h = harness();
        let (initiator, workload) = a_workload();
        let answer = h.workload_run(inline("k1"), &initiator, &workload).await;
        assert_eq!(answer["status"], "started", "{answer}");
        let registered = h.ephemeral.registered.lock().unwrap().clone();
        assert_eq!(registered.len(), 1);
        assert_eq!(registered[0].0, TenantId::consumer());
        assert_eq!(registered[0].1, workload.sub);
        let requests = h.starts.requests.lock().unwrap();
        assert_eq!(requests[0].workload_initiator, Some(initiator));
    }

    /// U3: one run per (tenant, source, key): a repeat answers the first
    /// run and starts and registers nothing more; another source is
    /// another key.
    #[tokio::test]
    async fn a_repeated_key_answers_its_first_run_and_starts_nothing() {
        let h = harness();
        let first = h.workflow_run(inline("k1")).await;
        let again = h.workflow_run(inline("k1")).await;
        assert_eq!(again["execution_id"], first["execution_id"], "{again}");
        assert_eq!(again["workflow"], first["workflow"], "{again}");
        assert_eq!(again["html_url"], first["html_url"], "{again}");
        assert_eq!(again["status"], "started", "{again}");
        assert_eq!(h.created(), 1);
        assert_eq!(h.ephemeral.registered.lock().unwrap().len(), 1);

        let mut other = inline("k1");
        other["source"] = json!("github");
        let elsewhere = h.workflow_run(other).await;
        assert_ne!(elsewhere["execution_id"], first["execution_id"]);
        assert_eq!(h.created(), 2);
    }

    /// zaru ITEM-1342: a run that fails after its spec is registered, or
    /// before it is started, answers a code beside its sentence, so its
    /// caller never has to read the sentence.
    #[tokio::test]
    async fn a_run_that_is_not_started_answers_a_code() {
        let h = harness();
        *h.starts.fail.lock().unwrap() = Some("the run's tree was not found".to_string());
        let answer = h.workflow_run(inline("k1")).await;
        assert_eq!(answer["code"], "workflow_not_started", "{answer}");
        assert_eq!(answer["retryable"], false, "{answer}");
        assert_eq!(
            answer["error"], "Failed to start workflow: the run's tree was not found",
            "{answer}"
        );
        *h.starts.fail.lock().unwrap() = None;
        let started = h.workflow_run(inline("k1")).await;
        assert_eq!(started["status"], "started", "{started}");

        h.with_transcribe_audio().await;
        let answer = h
            .workflow_run(json!({
                "name": "transcribe-audio",
                "input": {"audio_path": "recording.ogg"},
                "attachments": [attachment("DIALOGUE.ogg", "audio/ogg")],
            }))
            .await;
        assert_eq!(answer["code"], "invalid_run", "{answer}");
    }

    /// X2: a start whose tree's host or whose engine did not answer has its
    /// own code, can be called again, and lets its key go.
    #[tokio::test]
    async fn a_start_stopped_by_a_part_that_did_not_answer_can_be_called_again() {
        type Cause = fn() -> anyhow::Error;
        let causes: [(Cause, &str); 2] = [
            (
                || crate::domain::run_tree::TreeHostUnavailable("no answer".to_string()).into(),
                "repository_unavailable",
            ),
            (
                || {
                    crate::application::ports::WorkflowEngineUnavailable {
                        reason: "no answer".to_string(),
                        may_have_started: false,
                    }
                    .into()
                },
                "engine_unavailable",
            ),
        ];
        for (cause, code) in causes {
            let h = harness();
            *h.starts.broken.lock().unwrap() = Some(cause);
            let answer = h.workflow_run(inline("k1")).await;
            assert_eq!(answer["code"], code, "{answer}");
            assert_eq!(answer["retryable"], true, "{answer}");
            assert_eq!(
                answer["error"], "Failed to start workflow: no answer",
                "{answer}"
            );
            *h.starts.broken.lock().unwrap() = None;
            let started = h.workflow_run(inline("k1")).await;
            assert_eq!(started["status"], "started", "{started}");
        }
    }

    /// X1: a run refused for its goal carries the goal's word as its code.
    #[tokio::test]
    async fn a_run_refused_for_its_goal_answers_a_code() {
        let h = harness();
        let closed = h.goal_create().await;
        h.goal_cancel(closed).await;
        let answer = h
            .workflow_run(json!({ "name": "email-outreach", "goal_id": closed.to_string() }))
            .await;
        assert_eq!(answer["error"], "goal_not_open", "{answer}");
        assert_eq!(answer["code"], "goal_not_open", "{answer}");
        assert_eq!(answer["retryable"], false, "{answer}");
        assert!(answer["message"].is_string(), "{answer}");
        assert_eq!(h.created(), 0);
    }

    /// ADR-072 section 9: a start a rate limit refuses answers the limit and
    /// the seconds until its window closes as fields, so a caller knows when
    /// asking again can help without reading the sentence.
    #[tokio::test]
    async fn a_rate_limited_run_answers_when_its_window_closes() {
        use crate::domain::rate_limit::{
            RateLimitBucket, RateLimitExceeded, RateLimitResourceType, RateLimitScope,
        };
        let h = harness();
        let limit = RateLimitExceeded {
            resource_type: RateLimitResourceType::WorkflowExecution,
            scope: RateLimitScope::Tenant {
                tenant_id: TenantId::for_consumer_user(OWNER).unwrap(),
            },
            bucket: Some(RateLimitBucket::Monthly),
            limit: 100,
            remaining: 0,
            retry_after_seconds: 1_058_489,
        };
        *h.starts.limited.lock().unwrap() = Some(limit.clone());
        let answer = h.workflow_run(inline("k1")).await;
        assert_eq!(answer["code"], "rate_limited", "{answer}");
        assert_eq!(answer["retryable"], true, "{answer}");
        assert_eq!(answer["retry_after_seconds"], 1_058_489, "{answer}");
        assert_eq!(answer["resource_type"], "workflow_execution", "{answer}");
        assert_eq!(answer["bucket"], "monthly", "{answer}");
        assert_eq!(answer["error"], limit.to_string(), "{answer}");
        assert_eq!(answer["limit"], 100, "{answer}");
        assert!(answer["resets_at"].is_string(), "{answer}");
        assert!(!answer.to_string().contains("u-"), "{answer}");

        // The refused call let its key go.
        *h.starts.limited.lock().unwrap() = None;
        let started = h.workflow_run(inline("k1")).await;
        assert_eq!(started["status"], "started", "{started}");
    }

    /// U3: a key still starting answers `in_flight` with its run and the
    /// run's page; a call that started nothing lets its key go; a key needs
    /// its source.
    #[tokio::test]
    async fn a_key_in_flight_is_refused_and_a_refused_call_lets_its_key_go() {
        let h = harness();
        let held = ReceiptKey {
            tenant_id: TenantId::for_consumer_user(OWNER).unwrap(),
            source: "carbon-forge".to_string(),
            idempotency_key: "starting".to_string(),
        };
        let holder = crate::application::stimulus_router::Holder::new();
        h.receipts.reserve(&held, holder).await.unwrap();
        let answer = h.workflow_run(inline("starting")).await;
        assert_eq!(answer["code"], "in_flight", "{answer}");
        assert_eq!(answer["retryable"], true, "{answer}");
        let run = holder.execution_id.0;
        assert_eq!(answer["execution_id"], run.to_string(), "{answer}");
        assert_eq!(
            answer["html_url"],
            format!("https://myzaru.com/dashboard/executions/{run}?type=workflow"),
            "{answer}"
        );
        assert_eq!(h.created(), 0);

        *h.ephemeral.refuse.lock().unwrap() =
            Some(EphemeralRefusal::Invalid("not a workflow".to_string()));
        let refused = h.workflow_run(inline("k2")).await;
        assert_eq!(refused["code"], "invalid_spec", "{refused}");
        *h.ephemeral.refuse.lock().unwrap() = None;
        let started = h.workflow_run(inline("k2")).await;
        assert_eq!(started["status"], "started", "{started}");

        let mut no_source = inline("k3");
        no_source.as_object_mut().unwrap().remove("source");
        let answer = h.workflow_run(no_source).await;
        assert_eq!(answer["code"], "invalid_run", "{answer}");
        assert_eq!(h.created(), 1);
    }
}

/// AEGIS security-audits/020: `aegis.workflow.promote` and `.demote` take
/// whether their caller is an operator from the identity the dispatch was
/// authenticated as, never from the `roles` the caller passes.
#[cfg(test)]
mod scope_requester_tests {
    use super::*;
    use crate::domain::iam::tenant_scope::EscalationScope;
    use crate::domain::iam::{AegisRole, IdentityKind, TenantScope, ZaruTier};
    use crate::domain::security_context::SecurityContext;

    fn security_context() -> SecurityContext {
        SecurityContext {
            name: "zaru-free".to_string(),
            description: String::new(),
            capabilities: vec![],
            deny_list: vec![],
            metadata: crate::domain::security_context::SecurityContextMetadata {
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                version: 1,
            },
        }
    }

    fn consumer() -> (TenantId, TenantScope) {
        let tenant = TenantId::from_realm_slug("u-1").unwrap();
        let scope = TenantScope::new(
            tenant.clone(),
            IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Free,
                tenant_id: tenant.clone(),
            },
        );
        (tenant, scope)
    }

    fn identity(sub: &str, identity_kind: IdentityKind) -> crate::domain::iam::UserIdentity {
        crate::domain::iam::UserIdentity {
            sub: sub.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind,
        }
    }

    /// A consumer is no operator whatever its call says: the requester is
    /// built from the caller's identity alone, and the tools' `roles` and
    /// `user_id` arguments are read by nothing.
    #[test]
    fn a_consumer_is_no_operator_and_is_named_by_its_sub() {
        let (tenant, scope) = consumer();
        let caller = identity("consumer-sub", scope.identity_kind.clone());
        let requester = ToolInvocationService::resolve_scope_change_requester(
            Some(&caller),
            &security_context(),
            &tenant,
            &scope,
        );
        assert!(!requester.operator);
        assert_eq!(requester.user_id, "consumer-sub");
    }

    #[test]
    fn an_operator_identity_is_an_operator() {
        let tenant = TenantId::system();
        let kind = IdentityKind::Operator {
            aegis_role: AegisRole::Operator,
        };
        let scope = TenantScope::new(tenant.clone(), kind.clone());
        let requester = ToolInvocationService::resolve_scope_change_requester(
            Some(&identity("operator-sub", kind)),
            &security_context(),
            &tenant,
            &scope,
        );
        assert!(requester.operator);
        assert_eq!(requester.user_id, "operator-sub");
    }

    /// With no caller identity the requester is the security context, and
    /// no operator unless the scope is.
    #[test]
    fn with_no_identity_the_requester_is_the_security_context() {
        let (tenant, scope) = consumer();
        let requester = ToolInvocationService::resolve_scope_change_requester(
            None,
            &security_context(),
            &tenant,
            &scope,
        );
        assert!(!requester.operator);
        assert_eq!(requester.user_id, "zaru-free");
    }

    /// AEGIS DEC-97 c4 and DEC-76 c5 (Jeshua, aegis-architecture Q-4): a
    /// workflow's scope changes only for `aegis:operator` or `aegis:admin`.
    /// An `aegis:readonly` operator, or a key escalated as one, holding
    /// `workflow:deploy` is no scope-change requester; an operator and an
    /// admin are, by identity or by escalation.
    #[test]
    fn only_an_operator_or_admin_role_changes_a_scope() {
        let tenant = TenantId::system();
        for (role, may) in [
            (AegisRole::Admin, true),
            (AegisRole::Operator, true),
            (AegisRole::Readonly, false),
        ] {
            let kind = IdentityKind::Operator {
                aegis_role: role.clone(),
            };
            let scope = TenantScope::new(tenant.clone(), kind.clone());
            let requester = ToolInvocationService::resolve_scope_change_requester(
                Some(&identity("operator-sub", kind)),
                &security_context(),
                &tenant,
                &scope,
            );
            assert_eq!(requester.operator, may, "an {role:?} operator");
            let (home, consumer) = consumer();
            let escalated = consumer.with_operator_escalation(EscalationScope {
                aegis_role: role.clone(),
            });
            let requester = ToolInvocationService::resolve_scope_change_requester(
                None,
                &security_context(),
                &home,
                &escalated,
            );
            assert_eq!(requester.operator, may, "a key escalated as {role:?}");
        }
    }

    #[test]
    fn only_an_operator_or_an_escalated_key_is_an_operator_scope() {
        let (tenant, consumer) = consumer();
        assert!(!consumer.is_operator());
        assert!(!TenantScope::new(
            tenant.clone(),
            IdentityKind::ServiceAccount {
                client_id: "zaru-backend".to_string()
            }
        )
        .is_operator());
        assert!(!TenantScope::new(
            tenant.clone(),
            IdentityKind::TenantUser {
                tenant_slug: "acme".to_string()
            }
        )
        .is_operator());
        let mut escalated = TenantScope::new(
            tenant,
            IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: TenantId::from_realm_slug("u-2").unwrap(),
            },
        );
        escalated.operator_escalation = Some(EscalationScope {
            aegis_role: AegisRole::Admin,
        });
        assert!(escalated.is_operator());
    }

    /// AEGIS DEC-73 c14 (CLAUSE-1075; aegis-architecture ITEM-260): a
    /// dispatch answers a workflow gate as an operator (`aegis.workflow.signal`)
    /// only when its operator identity, or the operator escalation its SEAL
    /// session runs under, carries `aegis:operator` or `aegis:admin`. A
    /// Readonly identity or a Readonly escalation is no approver, and a plain
    /// consumer is none.
    #[test]
    fn only_an_operator_or_admin_role_decides_an_approval_by_identity_or_escalation() {
        let tenant = TenantId::system();
        for (role, may) in [
            (AegisRole::Admin, true),
            (AegisRole::Operator, true),
            (AegisRole::Readonly, false),
        ] {
            let scope = TenantScope::new(
                tenant.clone(),
                IdentityKind::Operator {
                    aegis_role: role.clone(),
                },
            );
            assert_eq!(scope.decides_approvals(), may, "an {role:?} operator");
            let (_, consumer) = consumer();
            let escalated = consumer.with_operator_escalation(EscalationScope {
                aegis_role: role.clone(),
            });
            assert!(escalated.is_operator());
            assert_eq!(
                escalated.decides_approvals(),
                may,
                "a key escalated as {role:?}"
            );
        }
        let (_, consumer) = consumer();
        assert!(!consumer.decides_approvals());
    }
}

impl ToolInvocationService {
    /// `aegis.workflow.archive` and `aegis.workflow.unarchive` (AEGIS
    /// ADR-148 A2): one of the tenant's workflow versions leaves its lists,
    /// or comes back. Nothing is deleted; a built-in's status is set by its
    /// deploy.
    pub(super) async fn invoke_aegis_workflow_archive_tool(
        &self,
        tool_name: &str,
        args: &mut Value,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        use crate::domain::repository::{StatusChange, BUILTIN_STATUS_REFUSAL};
        use crate::domain::workflow::WorkflowStatus;

        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(format!("{tool_name} requires 'name' string"))
            })?;
        let version = args
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let Some(repo) = &self.workflow_repository else {
            return Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": tool_name,
                "changed": false,
                "error": "Workflow repository not configured"
            })));
        };
        let status = if tool_name == "aegis.workflow.archive" {
            WorkflowStatus::Archived
        } else {
            WorkflowStatus::Active
        };
        let answer = match repo
            .change_status(&tenant_id, &name, version.as_deref(), status)
            .await
        {
            Ok(StatusChange::Changed(workflow)) => serde_json::json!({
                "tool": tool_name,
                "changed": true,
                "id": workflow.id.0.to_string(),
                "name": workflow.metadata.name,
                "version": workflow.metadata.version,
                "status": workflow.status.as_db_str(),
            }),
            Ok(StatusChange::NotFound) => serde_json::json!({
                "tool": tool_name,
                "changed": false,
                "error": format!("workflow '{name}' not found"),
            }),
            Ok(StatusChange::Global) => serde_json::json!({
                "tool": tool_name,
                "changed": false,
                "error": BUILTIN_STATUS_REFUSAL,
            }),
            Ok(StatusChange::Ambiguous { name, versions }) => serde_json::json!({
                "tool": tool_name,
                "changed": false,
                "error": StatusChange::<()>::ambiguous_sentence(&name, versions),
            }),
            Err(e) => serde_json::json!({
                "tool": tool_name,
                "changed": false,
                "error": e.to_string(),
            }),
        };
        Ok(ToolInvocationResult::Direct(answer))
    }

    /// `aegis.workflow.versions`: every version of the tenant's workflow
    /// of that name, newest first, each with its status and scope (AEGIS
    /// ADR-148).
    pub(super) async fn invoke_aegis_workflow_versions_tool(
        &self,
        args: &mut Value,
        scope: &crate::domain::iam::TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant_id = Self::enforce_tenant_arg(args, scope)?;
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| {
                SealSessionError::InvalidArguments(
                    "aegis.workflow.versions requires 'name' string".to_string(),
                )
            })?;
        let Some(repo) = &self.workflow_repository else {
            return Ok(ToolInvocationResult::Direct(serde_json::json!({
                "tool": "aegis.workflow.versions",
                "error": "Workflow repository not configured"
            })));
        };
        // The tenant's rows of the name and, for a tenant other than the
        // system's, the built-in's global rows, any status.
        let rows = async {
            let mut rows = repo.list_by_name_for_tenant(&tenant_id, &name).await?;
            if !tenant_id.is_system() {
                rows.extend(
                    repo.list_by_name_for_tenant(&TenantId::system(), &name)
                        .await?
                        .into_iter()
                        .filter(|w| w.scope == crate::domain::workflow::WorkflowScope::Global),
                );
            }
            Ok::<_, crate::domain::repository::RepositoryError>(rows)
        }
        .await;
        let answer = match rows {
            Ok(mut rows) => {
                rows.sort_by_key(|w| std::cmp::Reverse(w.created_at));
                let versions: Vec<Value> = rows
                    .iter()
                    .map(|workflow| {
                        serde_json::json!({
                            "id": workflow.id.0.to_string(),
                            "version": workflow.metadata.version,
                            "status": workflow.status.as_db_str(),
                            "scope": workflow.scope.to_string(),
                            "created_at": workflow.created_at.to_rfc3339(),
                        })
                    })
                    .collect();
                serde_json::json!({
                    "tool": "aegis.workflow.versions",
                    "name": name,
                    "count": versions.len(),
                    "versions": versions,
                })
            }
            Err(e) => serde_json::json!({
                "tool": "aegis.workflow.versions",
                "error": e.to_string(),
            }),
        };
        Ok(ToolInvocationResult::Direct(answer))
    }
}
