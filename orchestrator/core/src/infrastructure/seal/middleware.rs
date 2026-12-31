// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # SEAL Middleware (ADR-035 §4.3)
//!
//! The orchestrator-side middleware that intercepts every MCP tool call from
//! agent containers, verifies the SEAL envelope, and extracts the inner MCP
//! payload for forwarding to the appropriate tool server.
//!
//! ## Processing Pipeline
//!
//! ```text
//! incoming SealEnvelope
//!   └─ SealMiddleware::verify_and_unwrap(&session, &envelope)
//!         └─ SealSession::evaluate_call(envelope)   ← all checks
//!         └─ envelope.extract_arguments()            ← inner payload
//!               └─ forwarded to ToolRouter / MCP server
//! ```
//!
//! This component sits between the agent ingress (HTTP/gRPC) handler and the
//! `ToolRouter`. It must be invoked for **every** tool call, without exception.
use std::sync::Arc;

use serde_json::Value;
use tracing::{info, warn};

use crate::domain::mcp::PolicyViolation;
use crate::domain::rate_limit::{
    RateLimitEnforcer, RateLimitPolicyResolver, RateLimitResourceType, RateLimitScope,
};
use crate::domain::seal_session::{EnvelopeVerifier, SealSession, SealSessionError};
use crate::infrastructure::seal::nonce_store::{NonceOutcome, NonceStore};

/// Orchestrator middleware that verifies and unwraps incoming SEAL envelopes.
///
/// Holds optional rate-limit collaborators. When both `rate_limit_enforcer` and
/// `rate_limit_resolver` are `Some`, the middleware performs an ADR-072 rate limit
/// check after the `SecurityContext` policy evaluation succeeds.
pub struct SealMiddleware {
    rate_limit_enforcer: Option<Arc<dyn RateLimitEnforcer>>,
    rate_limit_resolver: Option<Arc<dyn RateLimitPolicyResolver>>,
    nonce_store: Option<Arc<dyn NonceStore>>,
}

impl SealMiddleware {
    /// Create a new middleware instance without rate limiting or replay
    /// protection. **Production wire-up MUST always supply a `NonceStore`**
    /// (see [`SealMiddleware::with_replay_protection`]); this constructor
    /// exists only for tests that drive the SEAL evaluation path directly.
    pub fn new() -> Self {
        Self {
            rate_limit_enforcer: None,
            rate_limit_resolver: None,
            nonce_store: None,
        }
    }

    /// Create a new middleware instance with optional rate limiting support.
    pub fn with_rate_limiting(
        rate_limit_enforcer: Option<Arc<dyn RateLimitEnforcer>>,
        rate_limit_resolver: Option<Arc<dyn RateLimitPolicyResolver>>,
    ) -> Self {
        Self {
            rate_limit_enforcer,
            rate_limit_resolver,
            nonce_store: None,
        }
    }

    /// Attach a [`NonceStore`] for replay protection (audit 002 §4.17).
    ///
    /// When configured, every envelope is checked against the store after
    /// signature verification: a previously-seen [`EnvelopeVerifier::replay_nonce`]
    /// within the freshness window is rejected with
    /// [`SealSessionError::ReplayProtectionFailed`].
    pub fn with_replay_protection(mut self, nonce_store: Arc<dyn NonceStore>) -> Self {
        self.nonce_store = Some(nonce_store);
        self
    }

    /// Replay protection alone (audit 002 §4.17): refuse an envelope whose
    /// nonce was already seen inside the freshness window, and record it
    /// otherwise. No security-context check: a caller that verified the
    /// session and the signature itself (the context-tools listing, AEGIS
    /// ADR-132 S8) uses it so a replayed request is refused as a replayed
    /// tool call is. Without a configured [`NonceStore`] it refuses nothing.
    ///
    /// # Errors
    ///
    /// [`SealSessionError::ReplayProtectionFailed`] for a nonce already seen.
    pub async fn check_replay(
        &self,
        session: &SealSession,
        envelope: &(impl EnvelopeVerifier + ?Sized),
    ) -> Result<(), SealSessionError> {
        let Some(store) = &self.nonce_store else {
            return Ok(());
        };
        let nonce = envelope.replay_nonce();
        match store.record(&nonce).await {
            Ok(NonceOutcome::Fresh) => Ok(()),
            Err(e) => {
                // A store that cannot decide refuses: replay protection is
                // never weakened by a database fault.
                warn!(session_id = %session.id, error = %e, "SEAL replay store could not decide; refusing the envelope");
                Err(SealSessionError::ReplayProtectionFailed(
                    "the replay record is unavailable".to_string(),
                ))
            }
            Ok(NonceOutcome::Replay) => {
                warn!(
                    session_id = %session.id,
                    "SEAL envelope replay detected (duplicate nonce within freshness window)"
                );
                metrics::counter!(
                    "aegis_seal_policy_violations_total",
                    "violation_type" => "replay_protection_failed"
                )
                .increment(1);
                Err(SealSessionError::ReplayProtectionFailed(
                    "envelope nonce already seen within freshness window".to_string(),
                ))
            }
        }
    }

    /// Verify the envelope against the given session and extract the inner MCP arguments.
    ///
    /// This is the **single choke-point** through which all MCP tool calls must pass.
    /// Calls [`crate::domain::seal_session::SealSession::evaluate_call`] which enforces
    /// session status, TTL, Ed25519 signature, and `SecurityContext` policy in order.
    ///
    /// When rate limiting is configured, an additional ADR-072 rate limit check is
    /// performed after the policy evaluation succeeds. If the rate limit is exceeded,
    /// a `PolicyViolation::RateLimitExceeded` error is returned.
    ///
    /// On success, returns the parsed arguments `Value` to be forwarded to the tool server.
    ///
    /// # Errors
    ///
    /// Returns a [`crate::domain::seal_session::SealSessionError`] variant on any
    /// enforcement failure. The caller should log the violation and return an MCP
    /// error response to the agent (do **not** forward the call).
    ///
    /// # Security
    ///
    /// The returned `Value` contains only the tool arguments stripped of the SEAL
    /// wrapper. The `security_token` and `signature` fields are never forwarded to
    /// the tool server, preserving credential isolation (ADR-033).
    pub async fn verify_and_unwrap(
        &self,
        session: &mut SealSession,
        envelope: &(impl EnvelopeVerifier + Send + Sync),
    ) -> Result<Value, SealSessionError> {
        info!("Verifying SEAL envelope for session {}", session.id);

        match session.evaluate_call(envelope) {
            Ok(()) => {
                info!("SEAL envelope verified successfully");

                // Audit 002 §4.17: Replay protection — reject any envelope
                // whose nonce (signature) we've seen inside the freshness
                // window. This runs BEFORE rate limiting so a replay does
                // not bump the legitimate caller's quota.
                self.check_replay(session, envelope).await?;

                // ADR-072: Rate limit check after policy evaluation succeeds.
                if let (Some(enforcer), Some(resolver)) =
                    (&self.rate_limit_enforcer, &self.rate_limit_resolver)
                {
                    let tool_name = envelope
                        .extract_tool_name()
                        .unwrap_or_else(|| "unknown".to_string());

                    if let Err(violation) =
                        check_rate_limit(&tool_name, enforcer.as_ref(), session, resolver.as_ref())
                            .await
                    {
                        warn!(
                            "Rate limit exceeded for tool '{}': {:?}",
                            tool_name, violation
                        );
                        metrics::counter!(
                            "aegis_seal_policy_violations_total",
                            "violation_type" => "rate_limit_exceeded"
                        )
                        .increment(1);
                        return Err(SealSessionError::PolicyViolation(violation));
                    }
                }

                if let Some(mut args) = envelope.extract_arguments() {
                    // ADR-073: Strip operator-only parameters from consumer tier
                    // contexts (zaru-*) and tenant user contexts (aegis-tenant-*,
                    // AEGIS security-audits/014). Neither may pass `force` or
                    // `version` to tool handlers — those are operator-level
                    // overrides.
                    if crate::domain::security_context::strips_operator_only_params(
                        &session.security_context.name,
                    ) {
                        strip_operator_only_params(&mut args);
                    }
                    Ok(args)
                } else {
                    Err(SealSessionError::MalformedPayload(
                        "missing arguments after envelope verification".to_string(),
                    ))
                }
            }
            Err(ref e) => {
                warn!("SEAL envelope verification failed: {}", e);

                // Emit ADR-058 BC-4 metrics for specific failure categories.
                match e {
                    SealSessionError::SignatureVerificationFailed(_) => {
                        metrics::counter!("aegis_seal_signature_failures_total").increment(1);
                    }
                    SealSessionError::PolicyViolation(violation) => {
                        let violation_type = match violation {
                            PolicyViolation::ToolNotAllowed { .. } => "tool_not_allowed",
                            PolicyViolation::ToolExplicitlyDenied { .. } => {
                                "tool_explicitly_denied"
                            }
                            PolicyViolation::RateLimitExceeded { .. } => "rate_limit_exceeded",
                            PolicyViolation::PathOutsideBoundary { .. } => "path_outside_boundary",
                            PolicyViolation::PathTraversalAttempt { .. } => {
                                "path_traversal_attempt"
                            }
                            PolicyViolation::DomainNotAllowed { .. } => "domain_not_allowed",
                            PolicyViolation::MissingRequiredArgument(_) => {
                                "missing_required_argument"
                            }
                            PolicyViolation::TimeoutExceeded { .. } => "timeout_exceeded",
                            PolicyViolation::CommandNotAllowed { .. } => "command_not_allowed",
                            PolicyViolation::SubcommandNotAllowed { .. } => {
                                "subcommand_not_allowed"
                            }
                            PolicyViolation::ConcurrentExecLimitExceeded { .. } => {
                                "concurrent_exec_limit_exceeded"
                            }
                            PolicyViolation::OutputSizeLimitExceeded { .. } => {
                                "output_size_limit_exceeded"
                            }
                            PolicyViolation::ExecTimeoutCeilingExceeded { .. } => {
                                "exec_timeout_ceiling_exceeded"
                            }
                        };
                        metrics::counter!("aegis_seal_policy_violations_total", "violation_type" => violation_type).increment(1);
                    }
                    _ => {}
                }

                Err(e.clone())
            }
        }
    }
}

/// Check rate limits for an SEAL tool call (ADR-072).
///
/// Resolves the effective policy for the tool's resource type, then checks and
/// increments the counter. Returns `Ok(())` if the call is within limits.
async fn check_rate_limit(
    tool_name: &str,
    enforcer: &dyn RateLimitEnforcer,
    session: &SealSession,
    resolver: &dyn RateLimitPolicyResolver,
) -> Result<(), PolicyViolation> {
    use crate::domain::iam::{IdentityKind, UserIdentity, ZaruTier};

    let resource_type = RateLimitResourceType::SealToolCall {
        tool_pattern: tool_name.to_string(),
    };

    // Build a minimal UserIdentity from the session metadata for policy resolution.
    let user_id = session
        .user_id
        .clone()
        .unwrap_or_else(|| session.agent_id.to_string());
    // Audit 002 §4.16: parse the stored tier claim using the canonical
    // case-insensitive parser. `serde_json::from_value::<ZaruTier>` would
    // require PascalCase and silently collapse every paying tier to `Free`
    // when given the lowercase claim value the session actually stores.
    let tier = match session.zaru_tier.as_deref() {
        Some(raw) => {
            ZaruTier::from_claim(raw).ok_or_else(|| PolicyViolation::RateLimitExceeded {
                resource_type: format!("{:?}", resource_type),
                bucket: "invalid_tier".into(),
                limit: 0,
                current: 0,
                retry_after_seconds: 0,
            })?
        }
        None => ZaruTier::Free,
    };
    // The session was attested by the SEAL handler with the resolved tenant
    // (per ADR-097). Use it as the canonical source — never fabricate
    // `TenantId::consumer()` as a fallback (that would route every consumer
    // user's rate-limit counters into one shared bucket).
    let tenant_id = session.tenant_id.clone();
    let identity = UserIdentity {
        sub: user_id.clone(),
        realm_slug: tenant_id.as_str().to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: tier,
            tenant_id: tenant_id.clone(),
        },
    };

    let policy = resolver
        .resolve_policy(&identity, &tenant_id, &resource_type)
        .await
        .map_err(|_e| PolicyViolation::RateLimitExceeded {
            resource_type: format!("{:?}", resource_type),
            bucket: "unknown".into(),
            limit: 0,
            current: 0,
            retry_after_seconds: 60,
        })?;

    // Audit 002 §4.15: bucket key MUST be (tenant_id, user_id). Without
    // tenant_id in the scope key, two consumer users carrying identical
    // user_ids in different tenants would share a single bucket and could
    // exhaust each other's quota. The session's `tenant_id` was bound at
    // attestation time and is the canonical source of truth.
    let scope = RateLimitScope::User {
        tenant_id: tenant_id.clone(),
        user_id,
    };

    let decision = enforcer
        .check_and_increment(&scope, &policy, 1)
        .await
        .map_err(|_e| PolicyViolation::RateLimitExceeded {
            resource_type: format!("{:?}", policy.resource_type),
            bucket: "unknown".into(),
            limit: 0,
            current: 0,
            retry_after_seconds: 60,
        })?;

    if !decision.allowed {
        return Err(PolicyViolation::RateLimitExceeded {
            resource_type: format!("{:?}", policy.resource_type),
            bucket: decision
                .exhausted_bucket
                .map(|b| format!("{b:?}"))
                .unwrap_or_default(),
            limit: decision.remaining.values().next().copied().unwrap_or(0),
            current: 0,
            retry_after_seconds: decision.retry_after_seconds.unwrap_or(60),
        });
    }

    Ok(())
}

/// Parameters that are restricted to operator-tier security contexts (ADR-073).
///
/// Consumer contexts (`zaru-free`, `zaru-pro`, `zaru-business`, `zaru-enterprise`)
/// and tenant user contexts (`aegis-tenant-*`) must not be able to pass these
/// to tool handlers. The middleware strips them
/// from the arguments `Value` before returning to the caller.
const OPERATOR_ONLY_PARAMS: &[&str] = &["force", "version"];

/// Remove operator-only keys from a `serde_json::Value` arguments object.
///
/// Only operates on `Value::Object` maps; other `Value` variants are left untouched
/// because tool arguments are always JSON objects per the MCP spec.
fn strip_operator_only_params(args: &mut Value) {
    if let Some(map) = args.as_object_mut() {
        for key in OPERATOR_ONLY_PARAMS {
            if map.remove(*key).is_some() {
                info!(
                    param = *key,
                    "Stripped operator-only parameter from consumer tier tool call"
                );
            }
        }
    }
}

impl Default for SealMiddleware {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::agent::AgentId;
    use crate::domain::execution::ExecutionId;
    use crate::domain::mcp::PolicyViolation;
    use crate::domain::security_context::{Capability, SecurityContext, SecurityContextMetadata};
    use serde_json::json;

    struct DummyEnvelope {
        signature_result: Result<(), SealSessionError>,
        tool_name: Option<String>,
        arguments: Option<Value>,
        nonce: String,
    }

    impl DummyEnvelope {
        #[allow(dead_code)]
        fn new(
            signature_result: Result<(), SealSessionError>,
            tool_name: Option<String>,
            arguments: Option<Value>,
        ) -> Self {
            // Default to a random nonce per envelope so unrelated tests do not
            // accidentally collide when a NonceStore is attached.
            Self {
                signature_result,
                tool_name,
                arguments,
                nonce: uuid::Uuid::new_v4().to_string(),
            }
        }

        #[allow(dead_code)]
        fn with_nonce(mut self, nonce: impl Into<String>) -> Self {
            self.nonce = nonce.into();
            self
        }
    }

    impl EnvelopeVerifier for DummyEnvelope {
        fn security_token(&self) -> &crate::domain::secrets::SensitiveString {
            static TOKEN: std::sync::LazyLock<crate::domain::secrets::SensitiveString> =
                std::sync::LazyLock::new(|| "token".into());
            &TOKEN
        }

        fn verify_signature(&self, _public_key_bytes: &[u8]) -> Result<(), SealSessionError> {
            self.signature_result.clone()
        }

        fn extract_tool_name(&self) -> Option<String> {
            self.tool_name.clone()
        }

        fn extract_arguments(&self) -> Option<Value> {
            self.arguments.clone()
        }

        fn replay_nonce(&self) -> String {
            self.nonce.clone()
        }
    }

    fn allow_all_context() -> SecurityContext {
        SecurityContext {
            name: "test".to_string(),
            description: "test".to_string(),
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

    fn denied_context() -> SecurityContext {
        SecurityContext {
            name: "locked-down".to_string(),
            description: "locked-down".to_string(),
            capabilities: vec![],
            deny_list: vec!["tool.run".to_string()],
            metadata: SecurityContextMetadata {
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                version: 1,
            },
        }
    }

    fn session_with_context(context: SecurityContext) -> SealSession {
        SealSession::new(
            AgentId::new(),
            ExecutionId::new(),
            vec![1, 2, 3],
            "token".to_string(),
            context,
            crate::domain::tenant::TenantId::consumer(),
        )
    }

    #[tokio::test]
    async fn verify_and_unwrap_returns_only_inner_arguments() {
        let middleware = SealMiddleware::new();
        let mut session = session_with_context(allow_all_context());
        let envelope = DummyEnvelope {
            signature_result: Ok(()),
            tool_name: Some("tool.run".to_string()),
            arguments: Some(json!({
                "path": "/workspace/file.txt",
                "flags": ["--check"]
            })),
            nonce: uuid::Uuid::new_v4().to_string(),
        };

        let args = middleware
            .verify_and_unwrap(&mut session, &envelope)
            .await
            .unwrap();

        assert_eq!(
            args,
            json!({
                "path": "/workspace/file.txt",
                "flags": ["--check"]
            })
        );
        assert!(args.get("security_token").is_none());
        assert!(args.get("signature").is_none());
    }

    #[tokio::test]
    async fn verify_and_unwrap_propagates_signature_failures() {
        let middleware = SealMiddleware::new();
        let mut session = session_with_context(allow_all_context());
        let envelope = DummyEnvelope {
            signature_result: Err(SealSessionError::SignatureVerificationFailed(
                "bad signature".to_string(),
            )),
            tool_name: Some("tool.run".to_string()),
            arguments: Some(json!({"path": "/workspace/file.txt"})),
            nonce: uuid::Uuid::new_v4().to_string(),
        };

        let error = middleware
            .verify_and_unwrap(&mut session, &envelope)
            .await
            .unwrap_err();

        assert_eq!(
            error,
            SealSessionError::SignatureVerificationFailed("bad signature".to_string())
        );
    }

    #[tokio::test]
    async fn verify_and_unwrap_rejects_missing_arguments_as_malformed_payload() {
        let middleware = SealMiddleware::new();
        let mut session = session_with_context(allow_all_context());
        let envelope = DummyEnvelope {
            signature_result: Ok(()),
            tool_name: Some("tool.run".to_string()),
            arguments: None,
            nonce: uuid::Uuid::new_v4().to_string(),
        };

        let error = middleware
            .verify_and_unwrap(&mut session, &envelope)
            .await
            .unwrap_err();

        assert_eq!(
            error,
            SealSessionError::MalformedPayload("missing arguments".to_string())
        );
    }

    /// Build a consumer-tier SecurityContext (zaru-* prefix) that allows all tools.
    fn consumer_context(tier: &str) -> SecurityContext {
        SecurityContext {
            name: format!("zaru-{tier}"),
            description: format!("Zaru {tier} consumer context"),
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

    #[tokio::test]
    async fn consumer_tier_strips_force_and_version_from_args() {
        let middleware = SealMiddleware::new();
        let mut session = session_with_context(consumer_context("free"));
        let envelope = DummyEnvelope {
            signature_result: Ok(()),
            tool_name: Some("aegis.agent.deploy".to_string()),
            arguments: Some(json!({
                "agent_name": "my-agent",
                "force": true,
                "version": "1.2.3"
            })),
            nonce: uuid::Uuid::new_v4().to_string(),
        };

        let args = middleware
            .verify_and_unwrap(&mut session, &envelope)
            .await
            .unwrap();

        assert!(
            args.get("force").is_none(),
            "force must be stripped for consumer tier"
        );
        assert!(
            args.get("version").is_none(),
            "version must be stripped for consumer tier"
        );
        assert_eq!(
            args.get("agent_name").unwrap(),
            "my-agent",
            "non-operator params preserved"
        );
    }

    #[tokio::test]
    async fn consumer_tier_strips_params_across_all_tiers() {
        let middleware = SealMiddleware::new();
        for tier in &["free", "pro", "business", "enterprise"] {
            let mut session = session_with_context(consumer_context(tier));
            let envelope = DummyEnvelope {
                signature_result: Ok(()),
                tool_name: Some("tool.run".to_string()),
                arguments: Some(json!({
                    "path": "/workspace",
                    "version": "2.0.0",
                    "force": false
                })),
                nonce: uuid::Uuid::new_v4().to_string(),
            };

            let args = middleware
                .verify_and_unwrap(&mut session, &envelope)
                .await
                .unwrap();

            assert!(
                args.get("force").is_none(),
                "force must be stripped for zaru-{tier}"
            );
            assert!(
                args.get("version").is_none(),
                "version must be stripped for zaru-{tier}"
            );
            assert!(
                args.get("path").is_some(),
                "path must be preserved for zaru-{tier}"
            );
        }
    }

    #[tokio::test]
    async fn operator_tier_preserves_force_and_version() {
        let middleware = SealMiddleware::new();
        // Non-zaru context (operator tier)
        let mut session = session_with_context(allow_all_context());
        let envelope = DummyEnvelope {
            signature_result: Ok(()),
            tool_name: Some("aegis.agent.deploy".to_string()),
            arguments: Some(json!({
                "agent_name": "my-agent",
                "force": true,
                "version": "1.2.3"
            })),
            nonce: uuid::Uuid::new_v4().to_string(),
        };

        let args = middleware
            .verify_and_unwrap(&mut session, &envelope)
            .await
            .unwrap();

        assert_eq!(
            args.get("force").unwrap(),
            true,
            "force preserved for operator tier"
        );
        assert_eq!(
            args.get("version").unwrap(),
            "1.2.3",
            "version preserved for operator tier"
        );
    }

    /// AEGIS security-audits/014: the tenant users' context strips them too.
    #[tokio::test]
    async fn tenant_user_context_strips_force_and_version() {
        let middleware = SealMiddleware::new();
        let mut context = consumer_context("enterprise");
        context.name = "aegis-tenant-user".to_string();
        let mut session = session_with_context(context);
        let envelope = DummyEnvelope {
            signature_result: Ok(()),
            tool_name: Some("aegis.agent.create".to_string()),
            arguments: Some(json!({
                "agent_name": "my-agent",
                "force": true,
                "version": "1.2.3"
            })),
            nonce: uuid::Uuid::new_v4().to_string(),
        };

        let args = middleware
            .verify_and_unwrap(&mut session, &envelope)
            .await
            .unwrap();

        assert!(args.get("force").is_none(), "force must be stripped");
        assert!(args.get("version").is_none(), "version must be stripped");
        assert_eq!(args.get("agent_name").unwrap(), "my-agent");
    }

    #[test]
    fn strip_operator_only_params_removes_correct_keys() {
        let mut args = json!({
            "name": "test",
            "force": true,
            "version": "1.0.0",
            "extra": 42
        });
        strip_operator_only_params(&mut args);
        assert!(args.get("force").is_none());
        assert!(args.get("version").is_none());
        assert_eq!(args.get("name").unwrap(), "test");
        assert_eq!(args.get("extra").unwrap(), 42);
    }

    #[test]
    fn strip_operator_only_params_noop_on_non_object() {
        let mut args = json!("just a string");
        strip_operator_only_params(&mut args);
        assert_eq!(args, json!("just a string"));
    }

    #[test]
    fn strip_operator_only_params_noop_when_keys_absent() {
        let mut args = json!({"path": "/workspace", "name": "test"});
        let expected = args.clone();
        strip_operator_only_params(&mut args);
        assert_eq!(args, expected);
    }

    #[tokio::test]
    async fn verify_and_unwrap_propagates_policy_violations() {
        let middleware = SealMiddleware::new();
        let mut session = session_with_context(denied_context());
        let envelope = DummyEnvelope {
            signature_result: Ok(()),
            tool_name: Some("tool.run".to_string()),
            arguments: Some(json!({"path": "/workspace/file.txt"})),
            nonce: uuid::Uuid::new_v4().to_string(),
        };

        let error = middleware
            .verify_and_unwrap(&mut session, &envelope)
            .await
            .unwrap_err();

        assert_eq!(
            error,
            SealSessionError::PolicyViolation(PolicyViolation::ToolExplicitlyDenied {
                tool_name: "tool.run".to_string(),
            })
        );
    }

    // -----------------------------------------------------------------------
    // Audit 002 regression tests
    //
    //   §4.15 — rate-limit bucket key must include `tenant_id`
    //   §4.16 — `ZaruTier::from_claim` must be case-insensitive and reject
    //           unknown values
    //   §4.17 — replayed envelopes within the freshness window must be
    //           rejected by the nonce store
    // -----------------------------------------------------------------------

    /// Audit 002 §4.15 regression — `RateLimitScope::User` MUST include the
    /// caller's `tenant_id`. Two consumer users carrying identical `user_id`
    /// values in different tenants must produce distinct bucket keys, otherwise
    /// a noisy tenant exhausts another tenant's quota.
    #[test]
    fn audit_4_15_rate_limit_user_scope_is_keyed_by_tenant() {
        use crate::domain::rate_limit::RateLimitScope;
        use crate::domain::tenant::TenantId;

        let tenant_a = TenantId::new("tenant-a".to_string()).expect("valid slug");
        let tenant_b = TenantId::new("tenant-b".to_string()).expect("valid slug");

        let scope_a = RateLimitScope::User {
            tenant_id: tenant_a.clone(),
            user_id: "shared-user".to_string(),
        };
        let scope_b = RateLimitScope::User {
            tenant_id: tenant_b.clone(),
            user_id: "shared-user".to_string(),
        };

        assert_ne!(
            scope_a, scope_b,
            "user buckets sharing a user_id across tenants MUST NOT collide"
        );

        // The postgres enforcer derives its column key from the scope; verify
        // the stored value namespace includes the tenant.
        let composite_a = match &scope_a {
            RateLimitScope::User { tenant_id, user_id } => {
                format!("{}:{}", tenant_id.as_str(), user_id)
            }
            _ => unreachable!(),
        };
        let composite_b = match &scope_b {
            RateLimitScope::User { tenant_id, user_id } => {
                format!("{}:{}", tenant_id.as_str(), user_id)
            }
            _ => unreachable!(),
        };
        assert_ne!(composite_a, composite_b);
        assert!(composite_a.starts_with(tenant_a.as_str()));
        assert!(composite_b.starts_with(tenant_b.as_str()));
    }

    /// Answers every resource with a policy of no windows.
    struct AnyPolicy;

    #[async_trait::async_trait]
    impl RateLimitPolicyResolver for AnyPolicy {
        async fn resolve_policy(
            &self,
            _: &crate::domain::iam::UserIdentity,
            _: &crate::domain::tenant::TenantId,
            resource_type: &RateLimitResourceType,
        ) -> Result<
            crate::domain::rate_limit::RateLimitPolicy,
            crate::domain::rate_limit::RateLimitError,
        > {
            Ok(crate::domain::rate_limit::RateLimitPolicy {
                resource_type: resource_type.clone(),
                windows: Default::default(),
            })
        }
    }

    /// Answers a resource with its policy in the caller's tier, and one the
    /// tier does not name with a policy of no windows.
    struct TierTable;

    #[async_trait::async_trait]
    impl RateLimitPolicyResolver for TierTable {
        async fn resolve_policy(
            &self,
            identity: &crate::domain::iam::UserIdentity,
            _: &crate::domain::tenant::TenantId,
            resource_type: &RateLimitResourceType,
        ) -> Result<
            crate::domain::rate_limit::RateLimitPolicy,
            crate::domain::rate_limit::RateLimitError,
        > {
            let crate::domain::iam::IdentityKind::ConsumerUser { zaru_tier, .. } =
                &identity.identity_kind
            else {
                panic!("a session's caller is resolved as a consumer");
            };
            Ok(crate::domain::rate_limit::tier_defaults(zaru_tier)
                .into_iter()
                .find(|policy| policy.resource_type == *resource_type)
                .unwrap_or(crate::domain::rate_limit::RateLimitPolicy {
                    resource_type: resource_type.clone(),
                    windows: Default::default(),
                }))
        }
    }

    /// Allows each scope as many charges as the policy's smallest window, one
    /// where the policy has none, and refuses the next.
    #[derive(Default)]
    struct Counted(std::sync::Mutex<Vec<RateLimitScope>>);

    #[async_trait::async_trait]
    impl RateLimitEnforcer for Counted {
        async fn check_and_increment(
            &self,
            scope: &RateLimitScope,
            policy: &crate::domain::rate_limit::RateLimitPolicy,
            _: u64,
        ) -> Result<
            crate::domain::rate_limit::RateLimitDecision,
            crate::domain::rate_limit::RateLimitError,
        > {
            let mut charged = self.0.lock().unwrap();
            let limit = policy.windows.values().map(|w| w.limit).min().unwrap_or(1);
            let made = charged.iter().filter(|made| *made == scope).count() as u64;
            let allowed = made < limit;
            charged.push(scope.clone());
            Ok(crate::domain::rate_limit::RateLimitDecision {
                allowed,
                resource_type: policy.resource_type.clone(),
                scope: scope.clone(),
                exhausted_bucket: None,
                retry_after_seconds: None,
                remaining: Default::default(),
            })
        }

        async fn give_back(
            &self,
            _: &RateLimitScope,
            _: &crate::domain::rate_limit::RateLimitPolicy,
            _: u64,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), crate::domain::rate_limit::RateLimitError> {
            unimplemented!("not exercised")
        }

        async fn remaining(
            &self,
            _: &RateLimitScope,
            _: &crate::domain::rate_limit::RateLimitPolicy,
        ) -> Result<
            std::collections::HashMap<crate::domain::rate_limit::RateLimitBucket, u64>,
            crate::domain::rate_limit::RateLimitError,
        > {
            unimplemented!("not exercised")
        }

        async fn record_report(
            &self,
            _: &RateLimitScope,
            _: &[(&crate::domain::rate_limit::RateLimitPolicy, u64)],
            _: &str,
        ) -> Result<bool, crate::domain::rate_limit::RateLimitError> {
            unimplemented!("not exercised")
        }
    }

    /// DEC-53 clause 7: a tool call is counted for the session's tenant and
    /// user, so one tenant's calls leave the same user id of another tenant
    /// its own count; a session with no user is counted for its agent.
    #[tokio::test]
    async fn two_tenants_sharing_a_user_id_are_each_held_to_their_own_count() {
        let session = |tenant: &str, user: Option<&str>| {
            let mut session = session_with_context(allow_all_context());
            session.tenant_id =
                crate::domain::tenant::TenantId::new(tenant.to_string()).expect("valid slug");
            session.user_id = user.map(str::to_string);
            session
        };
        let enforcer = Counted::default();
        let a = session("tenant-a", Some("shared-user"));
        let b = session("tenant-b", Some("shared-user"));
        let no_user = session("tenant-a", None);

        check_rate_limit("tool.run", &enforcer, &a, &AnyPolicy)
            .await
            .expect("tenant-a's first call");
        assert!(
            matches!(
                check_rate_limit("tool.run", &enforcer, &a, &AnyPolicy).await,
                Err(PolicyViolation::RateLimitExceeded { .. })
            ),
            "tenant-a's second call"
        );
        check_rate_limit("tool.run", &enforcer, &b, &AnyPolicy)
            .await
            .expect("tenant-b's first call, after tenant-a used up its own");
        check_rate_limit("tool.run", &enforcer, &no_user, &AnyPolicy)
            .await
            .expect("the first call of a session with no user");

        assert_eq!(
            enforcer.0.lock().unwrap().last(),
            Some(&RateLimitScope::User {
                tenant_id: no_user.tenant_id.clone(),
                user_id: no_user.agent_id.to_string(),
            })
        );
    }

    /// ADR-077 §7: a Free caller's 60 calls in an hour of the tool list, and
    /// of the tool search, are answered, and the 61st is refused; a Pro
    /// caller's 300 and 301st.
    #[tokio::test]
    async fn a_tool_list_or_search_past_the_tiers_hourly_limit_is_refused() {
        for (tier, limit) in [("free", 60), ("pro", 300)] {
            let mut session = session_with_context(consumer_context(tier));
            session.user_id = Some("a-person".to_string());
            session.zaru_tier = Some(tier.to_string());
            for tool in ["aegis.tools.list", "aegis.tools.search"] {
                let enforcer = Counted::default();
                for call in 1..=limit {
                    check_rate_limit(tool, &enforcer, &session, &TierTable)
                        .await
                        .unwrap_or_else(|e| panic!("{tier}: call {call} of {tool}: {e:?}"));
                }
                assert!(
                    matches!(
                        check_rate_limit(tool, &enforcer, &session, &TierTable).await,
                        Err(PolicyViolation::RateLimitExceeded { .. })
                    ),
                    "{tier}: call {} of {tool} was not refused",
                    limit + 1
                );
            }
        }
    }

    /// Audit 002 §4.16 regression — every casing of every tier value the
    /// session may carry MUST round-trip to the same enum, and unknown
    /// values must NOT silently collapse to `Free`.
    #[test]
    fn audit_4_16_zaru_tier_from_claim_is_case_insensitive() {
        use crate::domain::iam::ZaruTier;

        for raw in &["pro", "PRO", "Pro", "pRo", "  pro  "] {
            assert_eq!(
                ZaruTier::from_claim(raw),
                Some(ZaruTier::Pro),
                "tier claim {raw:?} must parse to Pro"
            );
        }
        for raw in &["enterprise", "ENTERPRISE", "Enterprise"] {
            assert_eq!(ZaruTier::from_claim(raw), Some(ZaruTier::Enterprise));
        }
        // Unknown / typo'd tier MUST NOT collapse silently to Free.
        assert!(
            ZaruTier::from_claim("PROO").is_none(),
            "unknown tier 'PROO' must return None — collapsing to Free is the §4.16 bug"
        );
        assert!(ZaruTier::from_claim("plat1num").is_none());
    }

    /// Audit 002 §4.17 regression — a replayed envelope (same nonce) within
    /// the freshness window must be rejected as
    /// [`SealSessionError::ReplayProtectionFailed`]; the second call must
    /// not reach the tool handler.
    #[tokio::test]
    async fn audit_4_17_replay_within_window_is_rejected() {
        use crate::infrastructure::seal::nonce_store::InMemoryNonceStore;

        let store: Arc<dyn NonceStore> = Arc::new(InMemoryNonceStore::new());
        let middleware = SealMiddleware::new().with_replay_protection(store);
        let mut session = session_with_context(allow_all_context());
        let nonce = "fixed-signature-bytes".to_string();

        let envelope_first = DummyEnvelope {
            signature_result: Ok(()),
            tool_name: Some("tool.run".to_string()),
            arguments: Some(json!({"path": "/workspace/file.txt"})),
            nonce: nonce.clone(),
        };
        let envelope_replay = DummyEnvelope {
            signature_result: Ok(()),
            tool_name: Some("tool.run".to_string()),
            arguments: Some(json!({"path": "/workspace/file.txt"})),
            nonce: nonce.clone(),
        };

        // First call passes.
        middleware
            .verify_and_unwrap(&mut session, &envelope_first)
            .await
            .expect("first call with fresh nonce must succeed");

        // Identical (envelope, signature) replayed within 30 s window — reject.
        let err = middleware
            .verify_and_unwrap(&mut session, &envelope_replay)
            .await
            .expect_err("replay within freshness window MUST be rejected");

        assert!(
            matches!(err, SealSessionError::ReplayProtectionFailed(_)),
            "expected ReplayProtectionFailed, got {err:?}"
        );
    }

    /// AEGIS ADR-132 S8: the replay-only check refuses a replayed envelope
    /// inside the window and reads no security context: a `tools/list`
    /// envelope on a session whose context admits nothing passes once.
    #[tokio::test]
    async fn the_replay_only_check_refuses_a_replay_and_reads_no_context() {
        use crate::infrastructure::seal::nonce_store::InMemoryNonceStore;

        let store: Arc<dyn NonceStore> = Arc::new(InMemoryNonceStore::new());
        let middleware = SealMiddleware::new().with_replay_protection(store);
        let mut admits_nothing = allow_all_context();
        admits_nothing.capabilities.clear();
        let session = session_with_context(admits_nothing);
        let listing = || DummyEnvelope {
            signature_result: Ok(()),
            tool_name: Some("tools/list".to_string()),
            arguments: Some(json!({})),
            nonce: "listing-signature-bytes".to_string(),
        };

        let mut complaints = Vec::new();
        if let Err(e) = middleware.check_replay(&session, &listing()).await {
            complaints.push(format!("a fresh listing was refused: {e:?}"));
        }
        match middleware.check_replay(&session, &listing()).await {
            Err(SealSessionError::ReplayProtectionFailed(_)) => {}
            other => complaints.push(format!("a replayed listing was not refused: {other:?}")),
        }
        assert!(complaints.is_empty(), "{}", complaints.join("\n"));
    }
}
