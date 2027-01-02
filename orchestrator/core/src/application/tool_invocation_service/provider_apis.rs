// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The operations of a REST API stored at the SEAL gateway, called for a
//! provider state (AEGIS ADR-157, Update of 2026-12-30). The gateway checks
//! each call again; what is checked here is refused before anything is sent.

use super::gateway::{binding_required, gateway_refusal, GatewayActing, GATEWAY_INVOKE_TIMEOUT};
use super::provider_api_objects::{ApiCalls, ApiOutcome};
use super::*;
use crate::application::credential_service::{AppTokenCall, ToolCallActor};
use crate::domain::app_connection::AppRepository;
use crate::domain::execution::{ContextChoice, ServerChoice};
use crate::domain::provider_api::{
    ApiAnswer, ApiCatalogue, ApiDescription, ApiKind, ApiOperation, ApiOwner, APP_CONNECTION,
};
use crate::domain::provider_registration::ToolConverge;
use crate::domain::seal_session::CallerAnswer;
use crate::domain::secrets::SensitiveString;
use crate::infrastructure::seal_gateway_proto::{
    CallApiOperationRequest, CredentialKind, DescribeApiRequest, ProviderCredential,
    RegistrationOwner, ResolvedCredential,
};

/// The gateway reads at most 8 MiB of an answer; written again as JSON text it
/// may be longer, and tonic's own limit is 4 MiB.
const MAX_ANSWER_MESSAGE: usize = 24 * 1024 * 1024;

fn on_the_wire(owner: ApiOwner) -> i32 {
    match owner {
        ApiOwner::Workspace => RegistrationOwner::Workspace as i32,
        ApiOwner::Platform => RegistrationOwner::Platform as i32,
    }
}

fn timed_out(call: &str) -> SealSessionError {
    SealSessionError::InternalError(format!(
        "seal tooling gateway {call} timeout after {}s",
        GATEWAY_INVOKE_TIMEOUT.as_secs()
    ))
}

impl ToolInvocationService {
    /// `api` as the gateway stores it now, where a registration of `owner` in
    /// `tenant_id` may name it.
    async fn describe_api(
        &self,
        tenant_id: &TenantId,
        api: uuid::Uuid,
        owner: ApiOwner,
    ) -> Result<ApiDescription, SealSessionError> {
        let mut client = self.connect_gateway().await?;
        let mut request = tonic::Request::new(DescribeApiRequest {
            tenant_id: tenant_id.as_str().to_string(),
            api_spec_id: api.to_string(),
            registration_owner: on_the_wire(owner),
        });
        self.authorize_gateway_request(&mut request).await?;
        let answer = tokio::time::timeout(GATEWAY_INVOKE_TIMEOUT, client.describe_api(request))
            .await
            .map_err(|_| timed_out("describe_api"))?
            .map_err(|status| gateway_refusal("describe_api", &api.to_string(), &status))?
            .into_inner();
        Ok(ApiDescription {
            operations: answer
                .operations
                .into_iter()
                .map(|operation| ApiOperation {
                    id: operation.operation_id,
                    method: operation.method,
                    path_parameters: operation.path_parameters,
                })
                .collect(),
            provider: Some(answer.provider).filter(|provider| !provider.is_empty()),
        })
    }

    /// The connection a call of `api` carries: for the platform's, the one
    /// the run or the conversation chose, which must be the person's own and
    /// active; for a workspace's, none. The newest is never taken in place of
    /// a choice. Of an App's connection, which the plan or the apply named
    /// itself, it is a short-lived token with the rights of a `plan` or those
    /// of an apply, for `repository` alone where the object stands in one.
    async fn api_connection(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        api: &ApiKind,
        plan: bool,
        repository: Option<&AppRepository>,
    ) -> Result<Option<(String, SensitiveString)>, SealSessionError> {
        if api.owner == ApiOwner::Workspace {
            return Ok(None);
        }
        let Some(provider) = api.connection.as_deref() else {
            return Err(SealSessionError::ConfigurationError(format!(
                "the provider {} names no connection",
                api.registration
            )));
        };
        if provider == APP_CONNECTION {
            let (Some(app), Some(user_id), Some(source), Some(rights)) = (
                &acting.app,
                acting.user_id.as_deref(),
                &self.tool_credentials,
                &api.rights,
            ) else {
                return Err(binding_required(
                    format!("The provider {} needs an App's connection that this plan or apply names itself, and it names none. Nothing was sent.", api.registration),
                    None,
                ));
            };
            let call = AppTokenCall {
                tenant_id,
                user_id,
                agent_id: acting.agent_id,
                run: acting.has_execution_record.then_some(run),
                app,
                rights: rights.of(plan),
                repository,
            };
            let token = source.app_token(&call).await.map_err(|why| {
                binding_required(
                    format!(
                        "The App's connection {} gave no token: {why}. This call was not sent.",
                        app.label
                    ),
                    None,
                )
            })?;
            return Ok(Some((provider.to_string(), token)));
        }
        let Some((user_id, source)) = acting
            .user_id
            .as_deref()
            .zip(self.tool_credentials.as_ref())
        else {
            return Err(binding_required(
                format!("This needs a person's own connection of '{provider}', and it acts for no person. Nothing was sent."),
                None,
            ));
        };
        let failed = |e: anyhow::Error| {
            SealSessionError::InternalError(format!(
                "reading the connections of '{provider}' failed: {e}"
            ))
        };
        let mine = source
            .context_bindings(tenant_id, user_id, provider)
            .await
            .map_err(failed)?;
        let refused = |why: &str| {
            let fitting: Vec<String> = mine
                .iter()
                .map(|binding| format!("{} ({})", binding.name, binding.id.0))
                .collect();
            let fitting = if fitting.is_empty() {
                "You have none that would fit.".to_string()
            } else {
                format!("Yours that would fit: {}.", fitting.join(", "))
            };
            binding_required(
                format!("This needs one connection of your own for '{provider}', and {why}. Nothing was sent. {fitting}"),
                None,
            )
        };
        let chosen = match acting.contexts.server(provider) {
            ServerChoice::Bindings(chosen) => match chosen.as_slice() {
                [only] => *only,
                _ => return Err(refused("several are chosen")),
            },
            ServerChoice::NotGiven | ServerChoice::None => {
                return Err(refused("none is chosen"));
            }
        };
        let not_yours = "the chosen one is no active connection of yours";
        if !mine.iter().any(|binding| binding.id == chosen) {
            return Err(refused(not_yours));
        }
        let actor = ToolCallActor {
            tenant_id,
            user_id,
            agent_id: acting.agent_id,
            workflow_id: acting.workflow_id,
            context: ContextChoice::Binding(chosen),
        };
        let token = if acting.has_execution_record {
            source
                .run_tool_server_credential(&actor, provider, run)
                .await
        } else {
            source.tool_server_credential(&actor, provider).await
        };
        match token.map_err(failed)? {
            Some(token) => Ok(Some((provider.to_string(), token))),
            None => Err(refused(not_yours)),
        }
    }

    /// Call one operation of `api`, for a `plan` or an apply of an object that
    /// stands in `repository`, if in one. `only_reads` is told to the gateway,
    /// which looks the method up itself.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn call_api_operation(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        api: &ApiKind,
        plan: bool,
        repository: Option<&AppRepository>,
        operation: &str,
        args: Value,
        only_reads: bool,
    ) -> Result<ApiAnswer, SealSessionError> {
        let connection = self
            .api_connection(run, tenant_id, acting, api, plan, repository)
            .await?;
        if connection.is_some() && !self.gateway_channel_is_confidential() {
            return Err(SealSessionError::InternalError(format!(
                "the SEAL gateway channel is not confidential; the call of '{operation}' was not sent"
            ))
            .answered(CallerAnswer::CredentialChannelNotConfidential));
        }
        let mut client = self
            .connect_gateway()
            .await?
            .max_decoding_message_size(MAX_ANSWER_MESSAGE);
        let mut request = tonic::Request::new(CallApiOperationRequest {
            execution_id: run.to_string(),
            tenant_id: tenant_id.as_str().to_string(),
            acting: Some(acting.to_proto()),
            api_spec_id: api.id.to_string(),
            operation_id: operation.to_string(),
            parameters_json: args.to_string(),
            registration_owner: on_the_wire(api.owner),
            read_only: only_reads,
            credential: connection.map(|(provider, token)| ProviderCredential {
                provider,
                credential: Some(ResolvedCredential {
                    kind: CredentialKind::BearerToken as i32,
                    value: token.expose().to_string(),
                }),
            }),
            slash_parameters: api.slash.clone(),
            policy: None,
        });
        self.authorize_gateway_request(&mut request).await?;
        let answer =
            tokio::time::timeout(GATEWAY_INVOKE_TIMEOUT, client.call_api_operation(request))
                .await
                .map_err(|_| timed_out("call_api_operation"))?
                .map_err(|status| gateway_refusal("call_api_operation", operation, &status))?
                .into_inner();
        let body = answer
            .body_json
            .map(|body| serde_json::from_str(&body))
            .transpose()
            .map_err(|e| {
                SealSessionError::InternalError(format!(
                    "the answer of '{operation}' is not JSON: {e}"
                ))
            })?;
        Ok(ApiAnswer {
            status: answer.status,
            body,
            message: answer.message,
        })
    }

    /// One resource of a stored API, as [`Self::provider_state_report`] tells
    /// it: read, and written where it differs when this is no plan and what
    /// was found is what `approved`, its card's plan, says; or why it failed.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn api_converge(
        &self,
        run: uuid::Uuid,
        tenant: &TenantId,
        acting: &GatewayActing,
        converge: ToolConverge,
        api: &ApiKind,
        check: bool,
        approved: Option<&Value>,
    ) -> Result<ApiOutcome, String> {
        let service = self
            .provider_state_service
            .as_ref()
            .ok_or("provider states are not available on this node")?;
        // An apply may have waited days for its approval since its calls were
        // made out, so its version of the registration, which may be removed
        // since, and the API are read as they are now.
        let pin = api.pin.as_ref().ok_or(
            "these calls do not say which version of their provider they are made through",
        )?;
        let now = service
            .registration_at(tenant, pin)
            .await
            .map_err(|e| e.to_string())?;
        let kind = api.still_in(&now).ok_or_else(|| {
            format!(
                "the provider {} changed since this plan or apply began, so nothing was sent",
                api.registration
            )
        })?;
        let description = self
            .describe_api(tenant, api.id, api.owner)
            .await
            .map_err(|e| e.to_string())?;
        if description.provider != api.connection {
            return Err(format!(
                "the api of the provider {} takes a connection of another provider than it names, so nothing was sent",
                api.registration
            ));
        }
        let problems = kind.operation_problems(&description);
        if !problems.is_empty() {
            return Err(problems.join("; "));
        }
        let named = |field: &str| {
            let name = converge.identity.get(field).and_then(Value::as_str);
            name.map(str::to_string).ok_or_else(|| {
                format!("{field}, which names its repository, is no text, so nothing was sent")
            })
        };
        let repository = match &api.repository {
            Some((owner, name)) => Some(AppRepository {
                owner: named(owner)?,
                name: named(name)?,
            }),
            None => None,
        };
        let calls = ApiCalls {
            service: self,
            run,
            tenant,
            acting,
            api,
            plan: check,
            repository,
            description: &description,
        };
        calls.converge(converge, check, approved).await
    }
}

#[async_trait::async_trait]
impl ApiCatalogue for ToolInvocationService {
    async fn describe(
        &self,
        tenant: &TenantId,
        api: uuid::Uuid,
        owner: ApiOwner,
    ) -> Result<ApiDescription, String> {
        self.describe_api(tenant, api, owner)
            .await
            .map_err(|e| e.to_string())
    }
}
