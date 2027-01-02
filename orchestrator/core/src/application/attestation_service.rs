// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Attestation Service (BC-12, ADR-035 §4.1)
//!
//! Application service that implements the SEAL attestation ceremony:
//! the one-time handshake by which an agent proves its identity and receives
//! a `SecurityToken` that authorises future MCP tool calls.
//!
//! ## Attestation Flow
//!
//! ```text
//! Agent container
//!   │  AttestationRequest { agent_id, execution_id, public_key_pem }
//!   ▼
//! AttestationServiceImpl.attest()
//!   1. Resolve SecurityContext for execution (loads from registry)
//!   2. Build ContextClaims (agent/exec IDs, 1hr expiry)
//!   3. SecurityTokenIssuer.issue()  →  RS256 JWT signed by orchestrator key
//!   4. Create SealSession  (stores session + public key)
//!   5. SealSessionRepository.save(session)
//!   ──────────────────────────────────────────────────────────────────────────
//!   AttestationResponse { security_token: JWT }
//!   ▼
//! Agent container  ← uses JWT in every subsequent SealEnvelope
//! ```
//!
//! ## Context Resolution
//!
//! Attestation must bind the issued token to a real execution-specific or
//! manifest-specific SEAL `SecurityContext`. If that mapping is unavailable,
//! attestation fails closed rather than minting a token against an inferred
//! default context.
//!
//! See ADR-035 §4.1, AGENTS.md §Attestation.

use anyhow::Result;
use async_trait::async_trait;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use std::sync::Arc;

use crate::application::agent::AgentLifecycleService;
use crate::application::execution::ExecutionService;
use crate::application::ports::{
    AttestationTokenClaims, ContainerNotOfExecution, ContainerVerificationPort, SealGatewayClient,
    SealSessionCreateRequest, SecurityTokenIssuerPort, TokenAudience,
};
use crate::domain::agent::AgentId;
use crate::domain::execution::ExecutionId;
use crate::domain::iam::ZaruTier;
use crate::domain::seal_session::SealSession;
use crate::domain::seal_session_repository::SealSessionRepository;
use crate::domain::secrets::SensitiveString;
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::security_context::security_context::validate_context_entitlement;
use crate::infrastructure::seal::attestation::{
    AttestationRequest, AttestationResponse, AttestationService,
};
use crate::infrastructure::seal::envelope::{
    normalize_public_key_bytes, AudienceClaim, ContextClaims,
};
use crate::infrastructure::seal::signature::SecurityTokenIssuer;

/// The principal asked to attest a security context its verified identity
/// does not entitle it to (AEGIS ADR-035 — Updates, the attest-authority
/// clauses). `reason` names the requested and the entitled context and goes
/// only to the operator's log: the route answers 403 `CONTEXT_NOT_ALLOWED`
/// with a fixed message that tells the caller nothing of which contexts
/// exist.
#[derive(Debug, thiserror::Error)]
#[error("SecurityContext entitlement violation: {reason}")]
pub struct ContextNotEntitled {
    pub reason: String,
}

/// Concrete implementation of the SEAL attestation ceremony.
///
/// Orchestrates the three domain/infrastructure dependencies needed to
/// complete a full attestation: context lookup, JWT issuance, and session
/// persistence.
///
/// When `execution_service` and `agent_lifecycle` are wired in, attestation
/// derives `allowed_tool_patterns` from the agent manifest's `spec.tools`
/// rather than from the named security context's capabilities. This ensures
/// that generated agents are bound to exactly the tools declared in their
/// manifest, not the broader system context that launched them.
pub struct AttestationServiceImpl {
    security_context_repo: Arc<dyn SecurityContextRepository>,
    seal_session_repo: Arc<dyn SealSessionRepository>,
    token_issuer: Arc<dyn SecurityTokenIssuerPort>,
    seal_gateway_client: Option<Arc<dyn SealGatewayClient>>,
    execution_service: Option<Arc<dyn ExecutionService>>,
    agent_lifecycle: Option<Arc<dyn AgentLifecycleService>>,
    container_verifier: Option<Arc<dyn ContainerVerificationPort>>,
    /// The remote servers' former names (Carbon Forge ADR-0198, Update of
    /// 2026-10-21, R3 step 1): the manifest-derived patterns name each
    /// server by its own name, as the execution's pre-created session does.
    former_names: crate::domain::node_config::FormerNames,
}

impl AttestationServiceImpl {
    pub fn new(
        security_context_repo: Arc<dyn SecurityContextRepository>,
        seal_session_repo: Arc<dyn SealSessionRepository>,
        token_issuer: Arc<dyn SecurityTokenIssuerPort>,
    ) -> Self {
        Self {
            security_context_repo,
            seal_session_repo,
            token_issuer,
            seal_gateway_client: None,
            execution_service: None,
            agent_lifecycle: None,
            container_verifier: None,
            former_names: Default::default(),
        }
    }

    /// Wire in the remote servers' former names (Carbon Forge ADR-0198,
    /// Update of 2026-10-21, R3 step 1).
    pub fn with_former_names(
        mut self,
        former_names: crate::domain::node_config::FormerNames,
    ) -> Self {
        self.former_names = former_names;
        self
    }

    pub fn with_gateway_client(mut self, gateway_client: Arc<dyn SealGatewayClient>) -> Self {
        self.seal_gateway_client = Some(gateway_client);
        self
    }

    /// Wire in a container verifier so attestation can confirm that
    /// the requesting container is actually running (ADR-035 §4.1).
    pub fn with_container_verifier(mut self, verifier: Arc<dyn ContainerVerificationPort>) -> Self {
        self.container_verifier = Some(verifier);
        self
    }

    /// Wire in execution and agent lifecycle services so that attestation can
    /// derive `allowed_tool_patterns` from the agent manifest's `spec.tools`.
    pub fn with_agent_manifest_tools(
        mut self,
        execution_service: Arc<dyn ExecutionService>,
        agent_lifecycle: Arc<dyn AgentLifecycleService>,
    ) -> Self {
        self.execution_service = Some(execution_service);
        self.agent_lifecycle = Some(agent_lifecycle);
        self
    }

    fn resolve_security_context_name(&self, request: &AttestationRequest) -> Result<String> {
        if let Some(security_context) = request
            .security_context
            .as_ref()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        {
            return Ok(security_context.to_string());
        }

        tracing::warn!(
            agent_id = ?request.agent_id,
            execution_id = ?request.execution_id,
            "Rejecting SEAL attestation because no execution-bound security context can be derived"
        );
        Err(anyhow::anyhow!(
            "SEAL attestation requires an explicit security_context or an execution-bound security context; none can be derived for agent {:?} execution {:?}",
            request.agent_id,
            request.execution_id
        ))
    }

    fn resolve_ids(&self, request: &AttestationRequest) -> Result<(AgentId, ExecutionId)> {
        match (&request.agent_id, &request.execution_id) {
            (Some(agent_id), Some(execution_id)) => Ok((
                AgentId::from_string(agent_id)?,
                ExecutionId(uuid::Uuid::parse_str(execution_id)?),
            )),
            _ if request.security_context.is_some() => Ok((AgentId::new(), ExecutionId::new())),
            _ => Err(anyhow::anyhow!(
                "SEAL attestation requires both agent_id and execution_id unless security_context is explicitly provided"
            )),
        }
    }

    fn resolve_principal_subject(&self, request: &AttestationRequest) -> Option<String> {
        request
            .principal_subject
            .as_ref()
            .or(request.user_id.as_ref())
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    }
}

/// The execution an attestation names: a present, non-empty, valid
/// `execution_id`. A malformed one is refused 400 by the route before the
/// service is reached; here it names none.
fn claimed_execution(request: &AttestationRequest) -> Option<ExecutionId> {
    let named = request.execution_id.as_deref().filter(|s| !s.is_empty())?;
    ExecutionId::from_string(named).ok()
}

#[async_trait]
impl AttestationService for AttestationServiceImpl {
    async fn attest_with_escalation(
        &self,
        request: AttestationRequest,
        operator_escalation: Option<crate::domain::seal_session::SealOperatorEscalation>,
    ) -> Result<AttestationResponse> {
        let result = self.attest_inner(request, operator_escalation).await;
        if result.is_err() {
            metrics::counter!("aegis_seal_attestations_total", "result" => "failure").increment(1);
        }
        result
    }
}

impl AttestationServiceImpl {
    /// aegis-architecture ITEM-310: an attestation naming `claimed` is
    /// admitted only when the session's user, the caller's own subject
    /// (DEC-35 CLAUSE-1055), is the person who started that execution, read
    /// in the session's tenant. A container never stands in for that person:
    /// its id is the caller's own statement. Anything this cannot tell (no execution service, no user, no such execution there)
    /// refuses. A refusal is answered as a container of another execution
    /// is: 403 `WORKLOAD_NOT_OF_EXECUTION`, naming no id.
    async fn require_the_executions_person(
        &self,
        request: &AttestationRequest,
        claimed: ExecutionId,
    ) -> Result<()> {
        let refused = || {
            anyhow::Error::new(ContainerNotOfExecution {
                container_id: request.container_id.clone().unwrap_or_default(),
                claimed: claimed.to_string(),
                found: None,
            })
        };
        let Some(executions) = &self.execution_service else {
            return Err(refused());
        };
        let Some(caller) = request.user_id.as_deref().filter(|s| !s.is_empty()) else {
            return Err(refused());
        };
        match executions
            .get_execution_for_tenant(&request.tenant_id, claimed)
            .await
        {
            Ok(execution) if execution.initiating_user_sub.as_deref() == Some(caller) => Ok(()),
            _ => Err(refused()),
        }
    }

    async fn attest_inner(
        &self,
        request: AttestationRequest,
        operator_escalation: Option<crate::domain::seal_session::SealOperatorEscalation>,
    ) -> Result<AttestationResponse> {
        let (agent_id, execution_id) = self.resolve_ids(&request)?;

        // 1. aegis-architecture ITEM-310: a session bound to a named
        // execution acts as that execution's person (DEC-132 CLAUSE-1129) and
        // with that run's chosen bindings (CLAUSE-1130), and the session's
        // user is the caller's own subject (DEC-35 CLAUSE-1055). So the
        // execution is bound only for its own person, on every branch, an
        // escalated key's included, and whatever container is named. It is
        // asked first: the runtime is asked nothing for anyone else.
        if let Some(claimed) = claimed_execution(&request) {
            self.require_the_executions_person(&request, claimed)
                .await?;
        }

        // 1a. Verify the requesting container is running (ADR-035 §4.1) and,
        // when the attestation names an execution, that it is that
        // execution's own container (ADR-035 Updates, volume 2, the Update of
        // 2026-10-21, E2 and E3). A container of another execution keeps its
        // typed error, which the route answers 403; every other failure is
        // worded as before.
        if let (Some(container_id), Some(verifier)) =
            (&request.container_id, &self.container_verifier)
        {
            let verified = match claimed_execution(&request) {
                Some(claimed) => {
                    verifier
                        .verify_container_of_execution(container_id, &claimed)
                        .await
                }
                None => verifier.verify_container_running(container_id).await,
            };
            verified.map_err(|e| {
                if e.is::<ContainerNotOfExecution>() {
                    e
                } else {
                    anyhow::anyhow!("Container identity verification failed: {e}")
                }
            })?;
        }

        // 1b. Resolve agent identity and applicable security context.
        let identity_tier = request.zaru_tier.as_deref().and_then(ZaruTier::from_claim);
        let context_name = crate::domain::security_context::security_context::attested_context_name(
            &self.resolve_security_context_name(&request)?,
            identity_tier.as_ref(),
        );

        // 1b. Enforce that the principal may attest this context: it owns
        // the name (ADR-056 Phase 5) and a `zaru-*` name is its own tier's.
        // `request.zaru_tier` is the verified identity's tier, set by the
        // route from the credential, never from the body.
        validate_context_entitlement(
            &context_name,
            &request.tenant_id,
            &request.realm,
            identity_tier.as_ref(),
        )
        .map_err(|reason| {
            tracing::warn!(
                context_name = %context_name,
                tenant_id = %request.tenant_id,
                realm = ?request.realm,
                "SecurityContext entitlement violation: {reason}"
            );
            anyhow::Error::new(ContextNotEntitled { reason })
        })?;

        let security_context = self
            .security_context_repo
            .find_by_name(&context_name)
            .await?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Security context '{}' not found for agent {:?}",
                    context_name,
                    request.agent_id
                )
            })?;

        // 2. Generate Claims. A machine token's session ends no later than
        // the token (AEGIS ADR-164 W6).
        let now = chrono::Utc::now();
        let mut expires = now + chrono::Duration::seconds(3600); // 1 hour expiration
        if let Some(workload) = &request.workload {
            if workload.not_after <= now {
                anyhow::bail!("the machine token has expired");
            }
            expires = expires.min(workload.not_after);
        }
        let mut claims = AttestationTokenClaims {
            agent_id: agent_id.0.to_string(),
            execution_id: execution_id.0.to_string(),
            security_context: security_context.name.clone(),
            iss: None, // Filled by issuer
            // aud and iat: the issuer's, from spec.seal. exp too, unless a
            // machine token caps the session at the token (AEGIS ADR-164 W6).
            aud: None,
            exp: request.workload.as_ref().map(|_| expires.timestamp()),
            iat: None,
            nbf: None,
            jti: Some(uuid::Uuid::new_v4().to_string()),
            sub: agent_id.0.to_string(),
            scp: security_context.name.clone(),
            wid: request
                .container_id
                .clone()
                .unwrap_or_else(|| execution_id.0.to_string()),
            tenant_id: Some(request.tenant_id.to_string()),
            // The limit counts characters, not UTF-8 bytes (ADR-035 Updates,
            // volume 2, the Update of 2026-10-21, E5).
            task_summary: request
                .task_summary
                .clone()
                .filter(|s| s.chars().count() <= 256),
        };

        // 3. Issue Token
        // A bearer credential from here on: held so that it prints redacted.
        let token = SensitiveString::new(self.token_issuer.issue(&mut claims).await?);

        // 4. Create and persist SEAL Session
        let public_key_bytes = normalize_public_key_bytes(&request.public_key_pem)?;
        let public_key_b64 = STANDARD.encode(&public_key_bytes);

        // Derive allowed_tool_patterns from the agent manifest's spec.tools when
        // execution and agent lifecycle services are available. This ensures generated
        // agents are bound to exactly the tools declared in their manifest rather than
        // the broader capabilities of the named system security context.
        let allowed_tool_patterns: Vec<String> = if let (Some(exec_svc), Some(agent_svc)) =
            (&self.execution_service, &self.agent_lifecycle)
        {
            // Only attempt manifest-derived patterns when an execution_id is present.
            // Zaru consumer sessions (no execution_id) fall back to context capabilities.
            if let (Some(exec_id_str), Ok(exec_uuid)) = (
                request.execution_id.as_deref(),
                uuid::Uuid::parse_str(request.execution_id.as_deref().unwrap_or("")),
            ) {
                // In the session's tenant, which the route proved the named
                // execution is in (DEC-83 CLAUSE-1040): never unscoped.
                match exec_svc
                    .get_execution_for_tenant(&request.tenant_id, ExecutionId(exec_uuid))
                    .await
                {
                    Ok(execution) => {
                        match agent_svc
                            .get_agent_visible(&execution.tenant_id, execution.agent_id)
                            .await
                        {
                            Ok(agent) => {
                                let manifest = self.former_names.manifest(agent.manifest);
                                let tools = manifest.spec.tools.clone();
                                // Zaru ADR-0055 D16: each declared context the
                                // dispatch filled adds its server's tools unless
                                // `spec.tools` names some of them, as at the
                                // session's pre-creation; decided on `spec.tools`
                                // alone, never on the fallback below.
                                let mut from_contexts = tools.clone();
                                crate::domain::agent::add_filled_context_patterns(
                                    &mut from_contexts,
                                    &manifest.spec.contexts,
                                    &self
                                        .former_names
                                        .execution_contexts(execution.input.contexts()),
                                );
                                if tools.is_empty() {
                                    tracing::debug!(
                                        execution_id = %exec_id_str,
                                        agent_id = %execution.agent_id,
                                        "Agent manifest has empty tools list; falling back to security context capabilities"
                                    );
                                    let mut patterns: Vec<String> = security_context
                                        .capabilities
                                        .iter()
                                        .map(|c| c.tool_pattern.clone())
                                        .collect();
                                    if !patterns.iter().any(|pattern| pattern == "*") {
                                        for pattern in from_contexts {
                                            if !patterns.contains(&pattern) {
                                                patterns.push(pattern);
                                            }
                                        }
                                    }
                                    patterns
                                } else {
                                    tracing::debug!(
                                        execution_id = %exec_id_str,
                                        agent_id = %execution.agent_id,
                                        tools = ?tools,
                                        "Derived allowed_tool_patterns from agent manifest spec.tools"
                                    );
                                    from_contexts
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    execution_id = %exec_id_str,
                                    error = %e,
                                    "Failed to load agent manifest for tool pattern derivation; falling back to security context capabilities"
                                );
                                security_context
                                    .capabilities
                                    .iter()
                                    .map(|c| c.tool_pattern.clone())
                                    .collect()
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            execution_id = %exec_id_str,
                            error = %e,
                            "Failed to load execution for tool pattern derivation; falling back to security context capabilities"
                        );
                        security_context
                            .capabilities
                            .iter()
                            .map(|c| c.tool_pattern.clone())
                            .collect()
                    }
                }
            } else {
                security_context
                    .capabilities
                    .iter()
                    .map(|c| c.tool_pattern.clone())
                    .collect()
            }
        } else {
            security_context
                .capabilities
                .iter()
                .map(|c| c.tool_pattern.clone())
                .collect()
        };
        let session_security_context_name = security_context.name.clone();
        let principal_subject = self.resolve_principal_subject(&request);
        let mut session = SealSession::new(
            agent_id,
            execution_id,
            public_key_bytes,
            token.clone(),
            security_context,
            request.tenant_id.clone(),
        )
        .with_principal_metadata(
            principal_subject.clone(),
            request.user_id.clone(),
            request.workload_id.clone(),
            request.zaru_tier.clone(),
        );
        // AEGIS security-audits/014 §5, B's caveat: the authenticated
        // caller's identity kind, as the route resolved it.
        session = session.with_caller_identity_kind(request.caller_identity_kind.clone());
        // Zaru ADR-0071 D1 (c): the credential that attested the session.
        session = session
            .with_attesting_credential(request.attested_by)
            .with_sign_in_client(request.sign_in_client.clone())
            // AEGIS DEC-93 clause 7: the scopes of the API key that did.
            .with_key_scopes(request.key_scopes.clone());
        if let Some(escalation) = operator_escalation {
            session = session.with_operator_escalation(escalation);
        }
        if let Some(workload) = request.workload {
            session = session
                .with_workload(workload.initiator)
                .ending_by(workload.not_after);
        }
        self.seal_session_repo.save(session).await?;

        // 4b. Pre-register session at the SEAL gateway (ADR-088 §A8).
        let expires_at = chrono::DateTime::from_timestamp(claims.exp.unwrap_or(0), 0)
            .unwrap_or_else(chrono::Utc::now)
            .to_rfc3339();
        if let Some(ref gateway_client) = self.seal_gateway_client {
            if let Err(e) = gateway_client
                .create_session(SealSessionCreateRequest {
                    execution_id: execution_id.0.to_string(),
                    agent_id: agent_id.0.to_string(),
                    security_context: session_security_context_name,
                    public_key_b64,
                    security_token: token.clone(),
                    session_status: "Active".to_string(),
                    expires_at: expires_at.clone(),
                    allowed_tool_patterns,
                    // Named when the run started; not known here.
                    volumes: None,
                })
                .await
            {
                tracing::warn!(
                    execution_id = %execution_id,
                    error = %e,
                    "Failed to pre-register SEAL session at gateway during attestation; agent can still proceed"
                );
            }
        }

        tracing::info!(
            agent_id = %claims.agent_id,
            execution_id = %claims.execution_id,
            security_context = %claims.security_context,
            principal_subject = principal_subject.as_deref().unwrap_or(""),
            user_id = request.user_id.as_deref().unwrap_or(""),
            workload_id = request.workload_id.as_deref().unwrap_or(""),
            zaru_tier = request.zaru_tier.as_deref().unwrap_or(""),
            "Issued SEAL session during attestation"
        );

        // 5. Emit metrics (ADR-058 BC-4)
        metrics::counter!("aegis_seal_attestations_total", "result" => "success").increment(1);
        metrics::gauge!("aegis_seal_sessions_active").increment(1.0);

        // 6. Return Response
        let session_id = claims.jti.clone();

        Ok(AttestationResponse {
            status: "success".to_string(),
            security_token: token,
            expires_at,
            session_id,
        })
    }
}

#[async_trait]
impl SecurityTokenIssuerPort for SecurityTokenIssuer {
    async fn issue(&self, claims: &mut AttestationTokenClaims) -> Result<String> {
        let aud = claims.aud.clone().map(|a| match a {
            TokenAudience::Single(s) => AudienceClaim::Single(s),
            TokenAudience::Multiple(v) => AudienceClaim::Multiple(v),
        });

        let mut inner_claims = ContextClaims {
            sub: claims.sub.clone(),
            security_context: claims.security_context.clone(),
            iss: claims.iss.clone(),
            aud,
            exp: claims.exp,
            iat: claims.iat,
            nbf: claims.nbf,
            jti: claims.jti.clone(),
            scp: claims.scp.clone(),
            wid: claims.wid.clone(),
            exec_id: claims.execution_id.clone(),
            tenant_id: claims.tenant_id.clone(),
            task_summary: claims.task_summary.clone(),
        };

        let token = SecurityTokenIssuer::issue(self, &mut inner_claims).await?;
        claims.iss = inner_claims.iss;
        claims.aud = inner_claims.aud.map(|a| match a {
            AudienceClaim::Single(s) => TokenAudience::Single(s),
            AudienceClaim::Multiple(v) => TokenAudience::Multiple(v),
        });
        claims.exp = inner_claims.exp;
        claims.iat = inner_claims.iat;
        Ok(token)
    }

    async fn sign_mint_attestation(
        &self,
        claims: &mut crate::application::ports::MintAttestationClaims,
    ) -> Result<String> {
        let now = chrono::Utc::now().timestamp();
        claims.iss = Some(self.issuer().to_string());
        claims.iat = Some(now);
        claims.exp = Some(now + crate::application::ports::MINT_ATTESTATION_LIFETIME_SECONDS);
        self.sign_typed(crate::application::ports::MINT_ATTESTATION_TYP, claims)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::iam::RealmKind;
    use crate::domain::security_context::capability::Capability;
    use crate::domain::security_context::{SecurityContext, SecurityContextMetadata};
    use crate::domain::tenant::TenantId;
    use crate::infrastructure::seal::session_repository::InMemorySealSessionRepository;
    use crate::infrastructure::seal::signature::SecurityTokenVerifier;
    use crate::infrastructure::security_context::InMemorySecurityContextRepository;
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    use ed25519_dalek::SigningKey;

    const TEST_RSA_PRIVATE_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAmWtpvUNARl+B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfx\nHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQn\nrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF+Twd1O4H2OMhYk6iATQqGzJQxKnd\nHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfdoNTqhedK2ImTQ0JDFwt5e1c/XCLT\nj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ//4kPyI0ik5AZAOZ0o2RSEZn0Gei\nW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQIDAQABAoIBAAEnNkNJUYPRDSzj\n6N6BEZeAp5WrVdIEhQLiR0dJXqhJ/4qD+CkWzpr2J0Lv6qmXIqYaLub+UzqqJBgp\nFdGIsFyK9T6egbTnilWcitSEXqM0zMdltix03/PQE4y+5bo/FkAvT3EEe5Kx4o8/\n64SDhqjwM3e/eRGRAJQVzOuiAIB5oy2JdDxa0JZXHU8ilKahu2GjpBAGajLD5T17\nZjHKsIfLJAQSqfxfCMnBIhqLVlUuWDoEIoBKv6bGHC7D6ElxvZRpb9JFuuigs/l5\n8rg+R7bv+7Uz9P0FVyyLFRt5puQJa1SuwgHhfK0KDnssWbeJhVXvmeSa3Z2cl0Wp\nbWT/XgECgYEA0iCyFhn3hnLlXBJHZGlTm/6qJpcSX9fIoLKMm1/GEXHJqSqyhWdE\nC7vJOkySHbNQ36sxxI+P2DteaEZMMwimzNFmw7Em1g334eTmXAhr/1qrFWzjysTN\nJWlsDfh7uDg/RO52P0kK723uvIrh82lf5Dva3wt99TH/R3TzLKXNbEsCgYEAuul/\nbE4glHKI9v4OZowrhBMnNCjpHMzS0aMLKpsu07ZVPn1HKnqxtt4IioiHQ9O0UcV6\nbXSYLhf42VxJYZ4xQ7uDGeB0Z84Pkd+d1S7ughV7QgweaIHmfAQAg+iSolOlcvyz\nM58zShVXiSaqzNp75Ai1tjkbuo/HWgLwvIDydrsCgYEAkwQXNYlzepkWykVrt+BN\nhD44lAls7KvQDkb+Q5NNxFTFkFt0TgwDOuZnEygRr0APnH5tsqXzMYnQMsrEc4xh\nD7qO2OowTuG1BlKdrdSioyWvv6zQ78Sj98H7vQaWoTyRX8wr5XlYck6LE1VkY2bd\nlZUfPKEQvqX9guRbY2iaAmMCgYA5Ptpv6V3BGXMpcpYmgjexs8wGBaGf2HuZCT6a\nRf0JioaBJQ1uzTUwtMAY7ce/1k8b3EeqzlLtixoEOGehJjogbIWynzQHtuy92KcW\na9FQthOSHvQRPffBc9hUjh6a6NN7bDnWTaP/xJmSv+z/4MqhBKnirYr4kKCVyODC\nWxvnkQKBgQDAL4bBoWRBtJJHLmMMgweY421W497kl4BvAiur36WT99fknp5ktqRU\nPxTp4+a+lU1gc393kfJvUeIVYX1vJs0tS+YkNVpCrC5hBmVaemd5Vav1q13+/sZ/\ncpc0iRy0EDCDXsAbf/guJdqShW1x1cB1moHFiM+8FsM80SsAZavjnQ==\n-----END RSA PRIVATE KEY-----";
    const TEST_RSA_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAmWtpvUNARl+B9DenjbtD\nMcwfwkX4k7xYgkbLBJ7ON2VUPEfxHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nN\nzjKRElPSp5PDDigKYJePhxPl1bQnrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF\n+Twd1O4H2OMhYk6iATQqGzJQxKndHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfd\noNTqhedK2ImTQ0JDFwt5e1c/XCLTj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ\n//4kPyI0ik5AZAOZ0o2RSEZn0GeiW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96s\nyQIDAQAB\n-----END PUBLIC KEY-----";

    fn test_context(name: &str) -> SecurityContext {
        SecurityContext {
            name: name.to_string(),
            description: "test context".to_string(),
            capabilities: vec![Capability {
                tool_pattern: "*".to_string(),
                path_allowlist: None,
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            }],
            deny_list: vec![],
            metadata: SecurityContextMetadata {
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                version: 1,
            },
        }
    }

    /// The caller is handed back the claims the token carries: the SEAL
    /// session the attestation persists expires when its token does, after
    /// `spec.seal.token_ttl_seconds`.
    #[tokio::test]
    async fn the_issuer_hands_back_the_claims_the_token_carries() {
        let seal = crate::domain::node_config::SealConfig {
            token_ttl_seconds: 90,
            ..Default::default()
        };
        let issuer =
            SecurityTokenIssuer::new(TEST_RSA_PRIVATE_PEM, "https://api.example.test", &seal)
                .unwrap();
        let mut claims = AttestationTokenClaims {
            agent_id: "agent-1".to_string(),
            execution_id: "exec-1".to_string(),
            security_context: "zaru-pro".to_string(),
            iss: None,
            aud: None,
            exp: None,
            iat: None,
            nbf: None,
            jti: None,
            sub: "agent-1".to_string(),
            scp: "zaru-pro".to_string(),
            wid: "exec-1".to_string(),
            tenant_id: None,
            task_summary: None,
        };
        SecurityTokenIssuerPort::issue(&issuer, &mut claims)
            .await
            .expect("token");
        assert_eq!(claims.iss.as_deref(), Some("https://api.example.test"));
        assert!(
            matches!(claims.aud, Some(TokenAudience::Single(ref aud)) if aud == "aegis-agents"),
            "the caller is not handed the token's audience: {:?}",
            claims.aud
        );
        let iat = claims
            .iat
            .expect("the caller is not handed the token's iat");
        assert_eq!(
            claims.exp,
            Some(iat + 90),
            "the caller is not handed the configured expiry"
        );
    }

    /// Carbon Forge ADR-0222 D3, AEGIS's side (D5): a mint attestation is
    /// signed with the SEAL key under its `kid`, as `typ` `seal-mint+jwt`,
    /// names the SEAL issuer and lives at most Carbon Forge's 900 seconds,
    /// whatever `spec.seal` says of security tokens; its audience is the one
    /// the caller names, never `spec.seal.audiences`.
    #[tokio::test]
    async fn a_mint_attestation_is_signed_with_the_seal_key_as_seal_mint_jwt_for_the_named_audience(
    ) {
        use crate::application::ports::{MintAttestationClaims, MINT_ATTESTATION_TYP};
        let seal = crate::domain::node_config::SealConfig {
            token_ttl_seconds: 86_400,
            ..Default::default()
        };
        let issuer =
            SecurityTokenIssuer::new(TEST_RSA_PRIVATE_PEM, "https://api.example.test", &seal)
                .unwrap();
        let mut claims = MintAttestationClaims {
            iss: None,
            aud: "https://forge.example.test".to_string(),
            iat: None,
            exp: None,
            jti: "jti-1".to_string(),
            tenant_id: "tenant-1".to_string(),
            exec_id: "exec-1".to_string(),
            workflow_id: "wf-1".to_string(),
            workflow_version: Some("1.0.0".to_string()),
            tree: Some("code/x".to_string()),
            lane: Some("feature/x".to_string()),
            composition_hash: Some("a".repeat(64)),
            candidate: None,
            pipeline_run: None,
        };
        let jws = SecurityTokenIssuerPort::sign_mint_attestation(&issuer, &mut claims)
            .await
            .expect("the attestation");
        let header = jsonwebtoken::decode_header(&jws).expect("header");
        assert_eq!(header.typ.as_deref(), Some(MINT_ATTESTATION_TYP));
        assert_eq!(header.kid.as_deref(), Some(issuer.kid()));
        let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
        validation.set_issuer(&["https://api.example.test"]);
        validation.set_audience(&["https://forge.example.test"]);
        let signed = jsonwebtoken::decode::<MintAttestationClaims>(
            &jws,
            &jsonwebtoken::DecodingKey::from_rsa_pem(TEST_RSA_PUBLIC_PEM.as_bytes()).unwrap(),
            &validation,
        )
        .expect("the attestation does not verify with the SEAL key for its audience")
        .claims;
        assert_eq!(signed, claims, "the caller is not handed the signed claims");
        let (iat, exp) = (signed.iat.unwrap(), signed.exp.unwrap());
        assert!(
            exp > iat && exp - iat <= 900,
            "the attestation lives {} s, past Carbon Forge's 900",
            exp - iat
        );
    }

    #[tokio::test]
    async fn attest_accepts_explicit_security_context_without_agent_or_execution_ids() {
        let security_context_repo = Arc::new(InMemorySecurityContextRepository::new());
        security_context_repo
            .save(test_context("zaru-pro"))
            .await
            .unwrap();
        let seal_session_repo = Arc::new(InMemorySealSessionRepository::new());
        let issuer = Arc::new(
            SecurityTokenIssuer::new(
                TEST_RSA_PRIVATE_PEM,
                "aegis-orchestrator",
                &Default::default(),
            )
            .unwrap(),
        );
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        let service =
            AttestationServiceImpl::new(security_context_repo, seal_session_repo.clone(), issuer);

        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let response = service
            .attest(AttestationRequest {
                workload: None,
                agent_id: None,
                execution_id: None,
                container_id: None,
                public_key_pem: STANDARD.encode(signing_key.verifying_key().as_bytes()),
                security_context: Some("zaru-pro".to_string()),
                principal_subject: Some("user-123".to_string()),
                user_id: Some("user-123".to_string()),
                caller_identity_kind: None,
                workload_id: Some("zaru-session-42".to_string()),
                zaru_tier: Some("pro".to_string()),
                tenant_id: TenantId::consumer(),
                realm: RealmKind::Consumer,
                task_summary: None,
                attested_by: crate::domain::seal_session::AttestingCredential::Interactive,
                sign_in_client: None,
                key_scopes: None,
            })
            .await
            .unwrap();

        let token = verifier.verify(response.security_token.expose()).unwrap();
        assert_eq!(token.claims.security_context, "zaru-pro");
        assert!(uuid::Uuid::parse_str(&token.claims.sub).is_ok());
        assert!(uuid::Uuid::parse_str(&token.claims.exec_id).is_ok());
        let saved_session = seal_session_repo
            .find_active_by_agent(&AgentId::from_string(&token.claims.sub).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved_session.principal_subject.as_deref(), Some("user-123"));
        assert_eq!(saved_session.user_id.as_deref(), Some("user-123"));
        assert_eq!(
            saved_session.workload_id.as_deref(),
            Some("zaru-session-42")
        );
        assert_eq!(saved_session.zaru_tier.as_deref(), Some("pro"));
    }

    /// AEGIS security-audits/014 §5, B's caveat: the session records the
    /// identity kind of the caller the route authenticated, so dispatch can
    /// rebuild an operator as an operator.
    #[tokio::test]
    async fn attestation_records_the_callers_kind_on_the_session() {
        let security_context_repo = Arc::new(InMemorySecurityContextRepository::new());
        security_context_repo
            .save(test_context("aegis-system-operator"))
            .await
            .unwrap();
        let seal_session_repo = Arc::new(InMemorySealSessionRepository::new());
        let issuer = Arc::new(
            SecurityTokenIssuer::new(
                TEST_RSA_PRIVATE_PEM,
                "aegis-orchestrator",
                &crate::domain::node_config::SealConfig::default(),
            )
            .unwrap(),
        );
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        let service =
            AttestationServiceImpl::new(security_context_repo, seal_session_repo.clone(), issuer);
        let operator = crate::domain::iam::IdentityKind::Operator {
            aegis_role: crate::domain::iam::AegisRole::Operator,
        };

        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let response = service
            .attest(AttestationRequest {
                workload: None,
                agent_id: None,
                execution_id: None,
                container_id: None,
                public_key_pem: STANDARD.encode(signing_key.verifying_key().as_bytes()),
                security_context: Some("aegis-system-operator".to_string()),
                principal_subject: None,
                user_id: Some("operator-sub".to_string()),
                caller_identity_kind: Some(operator.clone()),
                workload_id: None,
                zaru_tier: None,
                tenant_id: TenantId::system(),
                realm: RealmKind::System,
                task_summary: None,
                attested_by: crate::domain::seal_session::AttestingCredential::Interactive,
                sign_in_client: None,
                key_scopes: None,
            })
            .await
            .unwrap();

        let token = verifier.verify(response.security_token.expose()).unwrap();
        let saved_session = seal_session_repo
            .find_active_by_agent(&AgentId::from_string(&token.claims.sub).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved_session.caller_identity_kind, Some(operator));
    }

    #[tokio::test]
    async fn attest_rejects_unknown_explicit_security_context() {
        let security_context_repo = Arc::new(InMemorySecurityContextRepository::new());
        let seal_session_repo = Arc::new(InMemorySealSessionRepository::new());
        let issuer = Arc::new(
            SecurityTokenIssuer::new(
                TEST_RSA_PRIVATE_PEM,
                "aegis-orchestrator",
                &Default::default(),
            )
            .unwrap(),
        );
        let service = AttestationServiceImpl::new(security_context_repo, seal_session_repo, issuer);

        let response = service
            .attest(AttestationRequest {
                workload: None,
                agent_id: None,
                execution_id: None,
                container_id: None,
                public_key_pem: STANDARD.encode([1u8; 32]),
                security_context: Some("zaru-enterprise".to_string()),
                principal_subject: Some("user-456".to_string()),
                user_id: Some("user-456".to_string()),
                caller_identity_kind: None,
                workload_id: Some("zaru-session-99".to_string()),
                zaru_tier: Some("enterprise".to_string()),
                tenant_id: TenantId::consumer(),
                realm: RealmKind::Consumer,
                task_summary: None,
                attested_by: crate::domain::seal_session::AttestingCredential::Interactive,
                sign_in_client: None,
                key_scopes: None,
            })
            .await;

        assert!(response.is_err());
    }

    #[tokio::test]
    async fn attest_rejects_zaru_context_for_non_consumer_tenant() {
        let security_context_repo = Arc::new(InMemorySecurityContextRepository::new());
        security_context_repo
            .save(test_context("zaru-pro"))
            .await
            .unwrap();
        let seal_session_repo = Arc::new(InMemorySealSessionRepository::new());
        let issuer = Arc::new(
            SecurityTokenIssuer::new(
                TEST_RSA_PRIVATE_PEM,
                "aegis-orchestrator",
                &Default::default(),
            )
            .unwrap(),
        );
        let service = AttestationServiceImpl::new(security_context_repo, seal_session_repo, issuer);

        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let response = service
            .attest(AttestationRequest {
                workload: None,
                agent_id: None,
                execution_id: None,
                container_id: None,
                public_key_pem: STANDARD.encode(signing_key.verifying_key().as_bytes()),
                security_context: Some("zaru-pro".to_string()),
                principal_subject: None,
                user_id: None,
                caller_identity_kind: None,
                workload_id: None,
                zaru_tier: None,
                tenant_id: TenantId::system(),
                realm: RealmKind::System,
                task_summary: None,
                attested_by: crate::domain::seal_session::AttestingCredential::Interactive,
                sign_in_client: None,
                key_scopes: None,
            })
            .await;

        assert!(response.is_err());
        let err_msg = response.unwrap_err().to_string();
        assert!(
            err_msg.contains("entitlement violation"),
            "Expected entitlement violation error, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn attest_rejects_legacy_bare_context_name() {
        let security_context_repo = Arc::new(InMemorySecurityContextRepository::new());
        security_context_repo
            .save(test_context("research-safe"))
            .await
            .unwrap();
        let seal_session_repo = Arc::new(InMemorySealSessionRepository::new());
        let issuer = Arc::new(
            SecurityTokenIssuer::new(
                TEST_RSA_PRIVATE_PEM,
                "aegis-orchestrator",
                &Default::default(),
            )
            .unwrap(),
        );
        let service = AttestationServiceImpl::new(security_context_repo, seal_session_repo, issuer);

        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let response = service
            .attest(AttestationRequest {
                workload: None,
                agent_id: None,
                execution_id: None,
                container_id: None,
                public_key_pem: STANDARD.encode(signing_key.verifying_key().as_bytes()),
                security_context: Some("research-safe".to_string()),
                principal_subject: None,
                user_id: None,
                caller_identity_kind: None,
                workload_id: None,
                zaru_tier: None,
                tenant_id: TenantId::consumer(),
                realm: RealmKind::Consumer,
                task_summary: None,
                attested_by: crate::domain::seal_session::AttestingCredential::Interactive,
                sign_in_client: None,
                key_scopes: None,
            })
            .await;

        assert!(response.is_err());
        let err_msg = response.unwrap_err().to_string();
        assert!(
            err_msg.contains("tenant-namespaced naming convention"),
            "Expected legacy name rejection, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn attest_rejects_tenant_context_for_wrong_tenant() {
        let security_context_repo = Arc::new(InMemorySecurityContextRepository::new());
        security_context_repo
            .save(test_context("tenant-acme-corp-research"))
            .await
            .unwrap();
        let seal_session_repo = Arc::new(InMemorySealSessionRepository::new());
        let issuer = Arc::new(
            SecurityTokenIssuer::new(
                TEST_RSA_PRIVATE_PEM,
                "aegis-orchestrator",
                &Default::default(),
            )
            .unwrap(),
        );
        let service = AttestationServiceImpl::new(security_context_repo, seal_session_repo, issuer);

        // Use a different tenant slug
        let wrong_tenant = TenantId::from_realm_slug("other-corp").unwrap();
        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let response = service
            .attest(AttestationRequest {
                workload: None,
                agent_id: None,
                execution_id: None,
                container_id: None,
                public_key_pem: STANDARD.encode(signing_key.verifying_key().as_bytes()),
                security_context: Some("tenant-acme-corp-research".to_string()),
                principal_subject: None,
                user_id: None,
                caller_identity_kind: None,
                workload_id: None,
                zaru_tier: None,
                tenant_id: wrong_tenant,
                realm: RealmKind::Tenant {
                    slug: "other-corp".to_string(),
                },
                task_summary: None,
                attested_by: crate::domain::seal_session::AttestingCredential::Interactive,
                sign_in_client: None,
                key_scopes: None,
            })
            .await;

        assert!(response.is_err());
        let err_msg = response.unwrap_err().to_string();
        assert!(
            err_msg.contains("entitlement violation"),
            "Expected entitlement violation, got: {err_msg}"
        );
    }

    #[tokio::test]
    async fn attest_accepts_tenant_context_for_correct_tenant() {
        let security_context_repo = Arc::new(InMemorySecurityContextRepository::new());
        security_context_repo
            .save(test_context("tenant-acme-corp-research"))
            .await
            .unwrap();
        let seal_session_repo = Arc::new(InMemorySealSessionRepository::new());
        let issuer = Arc::new(
            SecurityTokenIssuer::new(
                TEST_RSA_PRIVATE_PEM,
                "aegis-orchestrator",
                &Default::default(),
            )
            .unwrap(),
        );
        let service =
            AttestationServiceImpl::new(security_context_repo, seal_session_repo.clone(), issuer);

        let correct_tenant = TenantId::from_realm_slug("acme-corp").unwrap();
        let signing_key = SigningKey::from_bytes(&[9u8; 32]);
        let response = service
            .attest(AttestationRequest {
                workload: None,
                agent_id: None,
                execution_id: None,
                container_id: None,
                public_key_pem: STANDARD.encode(signing_key.verifying_key().as_bytes()),
                security_context: Some("tenant-acme-corp-research".to_string()),
                principal_subject: None,
                user_id: None,
                caller_identity_kind: None,
                workload_id: None,
                zaru_tier: None,
                tenant_id: correct_tenant,
                realm: RealmKind::Tenant {
                    slug: "acme-corp".to_string(),
                },
                task_summary: None,
                attested_by: crate::domain::seal_session::AttestingCredential::Interactive,
                sign_in_client: None,
                key_scopes: None,
            })
            .await;

        assert!(response.is_ok());
    }
    /// The `task_summary` claim is dropped when it exceeds 256 characters and kept
    /// at exactly 256. Both sides of the boundary are asserted because the
    /// predicate is a `<=` and an off-by-one there silently changes what is
    /// embedded in every issued token.
    #[tokio::test]
    async fn attest_drops_task_summary_over_256_chars_and_keeps_256() {
        async fn issued_task_summary(summary: String) -> Option<String> {
            let security_context_repo = Arc::new(InMemorySecurityContextRepository::new());
            security_context_repo
                .save(test_context("zaru-pro"))
                .await
                .unwrap();
            let seal_session_repo = Arc::new(InMemorySealSessionRepository::new());
            let issuer = Arc::new(
                SecurityTokenIssuer::new(
                    TEST_RSA_PRIVATE_PEM,
                    "aegis-orchestrator",
                    &Default::default(),
                )
                .unwrap(),
            );
            let verifier = SecurityTokenVerifier::new(
                TEST_RSA_PUBLIC_PEM,
                "aegis-orchestrator",
                &["aegis-agents"],
            )
            .unwrap();
            let service =
                AttestationServiceImpl::new(security_context_repo, seal_session_repo, issuer);

            let signing_key = SigningKey::from_bytes(&[11u8; 32]);
            let response = service
                .attest(AttestationRequest {
                    workload: None,
                    agent_id: None,
                    execution_id: None,
                    container_id: None,
                    public_key_pem: STANDARD.encode(signing_key.verifying_key().as_bytes()),
                    security_context: Some("zaru-pro".to_string()),
                    principal_subject: None,
                    user_id: None,
                    caller_identity_kind: None,
                    workload_id: None,
                    zaru_tier: Some("pro".to_string()),
                    tenant_id: TenantId::consumer(),
                    realm: RealmKind::Consumer,
                    task_summary: Some(summary),
                    attested_by: crate::domain::seal_session::AttestingCredential::Interactive,
                    sign_in_client: None,
                    key_scopes: None,
                })
                .await
                .unwrap();

            verifier
                .verify(response.security_token.expose())
                .unwrap()
                .claims
                .task_summary
        }

        let at_limit = "a".repeat(256);
        assert_eq!(
            issued_task_summary(at_limit.clone()).await,
            Some(at_limit),
            "a 256-character task_summary is at the limit and must be kept"
        );

        assert_eq!(
            issued_task_summary("b".repeat(257)).await,
            None,
            "a 257-character task_summary is over the limit and must be dropped"
        );

        // The limit counts characters, not UTF-8 bytes: 256 two-byte
        // characters (512 bytes) are within it, 257 are not.
        let non_ascii_at_limit = "é".repeat(256);
        assert_eq!(
            issued_task_summary(non_ascii_at_limit.clone()).await,
            Some(non_ascii_at_limit),
            "a 256-character non-ASCII task_summary is at the limit and must be kept"
        );
        assert_eq!(
            issued_task_summary("é".repeat(257)).await,
            None,
            "a 257-character non-ASCII task_summary is over the limit and must be dropped"
        );
    }

    /// AEGIS ADR-164 W6: a machine token's session is the workload's, under
    /// the binding's context, and ends no later than the token: its SEAL
    /// token's `exp` and the session's `expires_at` are at most the token's
    /// `exp`. A token already expired attests nothing.
    #[tokio::test]
    async fn a_workloads_session_ends_no_later_than_its_machine_token() {
        use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
        use crate::infrastructure::seal::attestation::AttestedWorkload;
        let security_context_repo = Arc::new(InMemorySecurityContextRepository::new());
        security_context_repo
            .save(test_context("zaru-pro"))
            .await
            .unwrap();
        let seal_session_repo = Arc::new(InMemorySealSessionRepository::new());
        let issuer = Arc::new(
            SecurityTokenIssuer::new(
                TEST_RSA_PRIVATE_PEM,
                "aegis-orchestrator",
                &crate::domain::node_config::SealConfig::default(),
            )
            .unwrap(),
        );
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        let service =
            AttestationServiceImpl::new(security_context_repo, seal_session_repo.clone(), issuer);
        let initiator = WorkloadInitiator {
            binding: MachineTokenBinding {
                id: uuid::Uuid::new_v4(),
                revision: 2,
            },
            issuer: uuid::Uuid::new_v4(),
            src: serde_json::json!({ "sha": "0123abcd" }),
        };
        let tenant = TenantId::consumer();
        let sub = initiator.subject(&tenant);
        let request = |not_after: chrono::DateTime<chrono::Utc>| AttestationRequest {
            workload: Some(AttestedWorkload {
                initiator: initiator.clone(),
                not_after,
            }),
            agent_id: None,
            execution_id: None,
            container_id: None,
            public_key_pem: STANDARD.encode(
                SigningKey::from_bytes(&[7u8; 32])
                    .verifying_key()
                    .as_bytes(),
            ),
            security_context: Some("zaru-pro".to_string()),
            principal_subject: Some(sub.clone()),
            user_id: Some(sub.clone()),
            caller_identity_kind: Some(initiator.identity(&sub, &tenant).identity_kind),
            workload_id: None,
            zaru_tier: Some("pro".to_string()),
            tenant_id: tenant.clone(),
            realm: RealmKind::Consumer,
            task_summary: None,
            attested_by: crate::domain::seal_session::AttestingCredential::Workload {
                profile: uuid::Uuid::new_v4(),
                binding: initiator.binding.id,
            },
            sign_in_client: None,
            key_scopes: None,
        };

        let token_exp = chrono::Utc::now() + chrono::Duration::seconds(300);
        let response = service.attest(request(token_exp)).await.unwrap();
        let token = verifier.verify(response.security_token.expose()).unwrap();
        assert!(
            token.claims.exp.unwrap() <= token_exp.timestamp(),
            "the SEAL token outlives the machine token"
        );
        let saved = seal_session_repo
            .find_active_by_agent(&AgentId::from_string(&token.claims.sub).unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(saved.expires_at <= token_exp, "{}", saved.expires_at);
        assert_eq!(saved.workload.as_ref(), Some(&initiator));
        assert_eq!(saved.user_id.as_deref(), Some(sub.as_str()));

        let expired = service
            .attest(request(chrono::Utc::now() - chrono::Duration::seconds(1)))
            .await;
        assert!(expired.is_err(), "an expired machine token attested");
    }
}
