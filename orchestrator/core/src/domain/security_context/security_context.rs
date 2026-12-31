// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # SecurityContext Aggregate (BC-4/BC-12, ADR-035)
//!
//! Defines the named permission boundary used by the SEAL protocol layer.
//! A `SecurityContext` is the **protocol-level** policy object — it controls which
//! MCP tools an agent may invoke, with what arguments, from which paths/domains,
//! and at what rate.
//!
//! This is distinct from the *infrastructure-level* `SecurityPolicy` in
//! [`crate::domain::policy`], which controls container networking, filesystem mounts,
//! and resource limits enforced by the OS.
//!
//! ## Evaluation Algorithm
//!
//! [`SecurityContext::evaluate`] applies rules in this exact order:
//! 1. **Deny list** — explicit denies always win
//! 2. **Capability scan** — find the first matching `Capability` that permits the call
//! 3. **Default deny** — no matching capability means the call is rejected
//!
//! ## Named Contexts
//!
//! Contexts are identified by name (e.g. `"research-safe"`, `"coder-unrestricted"`,
//! `"zaru-free"`). The agent manifest declares the context name; the orchestrator
//! looks it up via [`crate::domain::security_context::SecurityContextRepository`]
//! during attestation.
//!
//! See ADR-035 (SEAL Implementation), AGENTS.md §SEAL Protocol Domain.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

use super::capability::Capability;
use crate::domain::iam::{IdentityKind, RealmKind, ZaruTier};
use crate::domain::tenant::TenantId;

/// Describes why a tool invocation was rejected by security policy evaluation.
///
/// Part of the Security Context bounded context (BC-4). Returned by
/// [`SecurityContext::evaluate`] and [`Capability::allows`] when a tool call
/// violates the configured security constraints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyViolation {
    ToolNotAllowed {
        tool_name: String,
        allowed_tools: Vec<String>,
    },
    ToolExplicitlyDenied {
        tool_name: String,
    },
    RateLimitExceeded {
        resource_type: String,
        bucket: String,
        limit: u64,
        current: u64,
        retry_after_seconds: u64,
    },
    PathOutsideBoundary {
        path: PathBuf,
        allowed_paths: Vec<PathBuf>,
    },
    PathTraversalAttempt {
        path: PathBuf,
    },
    DomainNotAllowed {
        domain: String,
        allowed_domains: Vec<String>,
    },
    MissingRequiredArgument(String),
    TimeoutExceeded {
        tool_name: String,
        max_duration: Duration,
    },
    CommandNotAllowed {
        command: String,
        allowed_commands: Vec<String>,
    },
    SubcommandNotAllowed {
        command: String,
        subcommand: String,
        allowed_subcommands: Vec<String>,
    },
    ConcurrentExecLimitExceeded {
        limit: u32,
        active: u32,
    },
    OutputSizeLimitExceeded {
        actual_bytes: u64,
        max_bytes: u64,
    },
    ExecTimeoutCeilingExceeded {
        requested_secs: u32,
        ceiling_secs: u32,
    },
}

impl std::fmt::Display for PolicyViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PolicyViolation::ToolNotAllowed { tool_name, allowed_tools } => write!(
                f,
                "tool '{}' is not allowed; permitted tools: [{}]",
                tool_name,
                allowed_tools.join(", ")
            ),
            PolicyViolation::ToolExplicitlyDenied { tool_name } => {
                write!(f, "tool '{}' is explicitly denied", tool_name)
            }
            PolicyViolation::RateLimitExceeded {
                resource_type,
                bucket,
                limit,
                current,
                retry_after_seconds,
            } => write!(
                f,
                "rate limit exceeded for {resource_type}/{bucket}: {current}/{limit}, retry after {retry_after_seconds}s"
            ),
            PolicyViolation::PathOutsideBoundary { path, allowed_paths } => write!(
                f,
                "path '{}' is outside allowed boundaries: [{}]",
                path.display(),
                allowed_paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            PolicyViolation::PathTraversalAttempt { path } => {
                write!(f, "path traversal attempt detected: '{}'", path.display())
            }
            PolicyViolation::DomainNotAllowed { domain, allowed_domains } => write!(
                f,
                "domain '{}' is not allowed; permitted domains: [{}]",
                domain,
                allowed_domains.join(", ")
            ),
            PolicyViolation::MissingRequiredArgument(arg) => {
                write!(f, "missing required argument: '{arg}'")
            }
            PolicyViolation::TimeoutExceeded { tool_name, max_duration } => write!(
                f,
                "tool '{}' exceeded max duration of {:?}",
                tool_name, max_duration
            ),
            PolicyViolation::CommandNotAllowed { command, allowed_commands } => write!(
                f,
                "command '{}' is not allowed; permitted commands: [{}]",
                command,
                allowed_commands.join(", ")
            ),
            PolicyViolation::SubcommandNotAllowed {
                command,
                subcommand,
                allowed_subcommands,
            } => write!(
                f,
                "subcommand '{}' is not allowed for '{}'; permitted subcommands: [{}]",
                subcommand,
                command,
                allowed_subcommands.join(", ")
            ),
            PolicyViolation::ConcurrentExecLimitExceeded { limit, active } => {
                write!(f, "concurrent execution limit of {limit} exceeded (active={active})")
            }
            PolicyViolation::OutputSizeLimitExceeded { actual_bytes, max_bytes } => write!(
                f,
                "output size {actual_bytes} bytes exceeds maximum of {max_bytes} bytes"
            ),
            PolicyViolation::ExecTimeoutCeilingExceeded { requested_secs, ceiling_secs } => write!(
                f,
                "exec timeout ceiling exceeded: requested={requested_secs}s, ceiling={ceiling_secs}s"
            ),
        }
    }
}

/// Audit metadata for a [`SecurityContext`] record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecurityContextMetadata {
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Monotonically incrementing version number. Incremented on every `update_agent` call.
    pub version: u32,
}

/// Named permission boundary for agent MCP tool access (BC-12 SEAL, ADR-035).
///
/// **Aggregate root** for the Security Context bounded context. Owned by the
/// orchestrator; referenced in `SealSession` by value (cloned at attestation time
/// so per-execution policy snapshots are immune to runtime context updates).
///
/// # Invariants
///
/// - `name` is unique across all contexts in the registry.
/// - `deny_list` entries take precedence over any matching `capabilities` entry.
/// - An empty `capabilities` vec means **no tools are allowed** (most restrictive).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecurityContext {
    /// Unique name identifying this context (e.g. `"research-safe"`, `"zaru-free"`).
    pub name: String,
    /// Human-readable description shown in the Zaru client admin console.
    pub description: String,
    /// Permitted tool capabilities. Evaluated in order; first match wins.
    pub capabilities: Vec<Capability>,
    /// Tool names explicitly denied regardless of any matching `capabilities` entry.
    pub deny_list: Vec<String>,
    /// Audit metadata (timestamps, version).
    pub metadata: SecurityContextMetadata,
}

impl SecurityContext {
    /// Determine whether this context may invoke a tool by name, ignoring runtime-only
    /// constraints such as path, command, or URL arguments.
    pub fn permits_tool_name(&self, tool_name: &str) -> bool {
        if self.deny_list.contains(&tool_name.to_string()) {
            return false;
        }

        self.capabilities
            .iter()
            .any(|capability| capability.matches_tool_name(tool_name))
    }

    /// Whether this context may invoke some tool named `<family>.<tool>` by
    /// name (AEGIS ADR-140 D2's check of a profile's `<family>.*` pattern):
    /// a capability pattern of `*`, a `<prefix>.*` pattern overlapping the
    /// family, or an exact name in the family that the deny list does not
    /// name. Read-only; the dispatch's own check is [`Self::evaluate`].
    pub fn admits_some_tool_of(&self, family: &str) -> bool {
        let family_prefix = format!("{family}.");
        self.capabilities.iter().any(|capability| {
            let pattern = capability.tool_pattern.as_str();
            if pattern == "*" {
                return true;
            }
            match pattern.strip_suffix(".*") {
                // The capability matches every name starting with `stem`.
                Some(stem) => family_prefix.starts_with(stem) || stem.starts_with(&family_prefix),
                None => {
                    pattern.len() > family_prefix.len()
                        && pattern.starts_with(&family_prefix)
                        && !self.deny_list.iter().any(|denied| denied == pattern)
                }
            }
        })
    }

    /// The env_var_denylist entries of every capability admitting `cmd.run`,
    /// which a dispatch scrubs on top of the default one (ADR-040
    /// §Environment Variable Scrubbing; zaru ITEM-1482).
    pub fn cmd_run_env_var_denylist(&self) -> Vec<String> {
        self.capabilities
            .iter()
            .filter(|capability| capability.matches_tool_name("cmd.run"))
            .flat_map(|capability| capability.env_var_denylist.iter().flatten().cloned())
            .collect()
    }

    /// Evaluate whether a tool call is permitted by this `SecurityContext`.
    ///
    /// Applies the three-step policy algorithm:
    /// 1. Deny list check (explicit denies win over any capability)
    /// 2. Linear capability scan (first accepting capability returns `Ok(())`)
    /// 3. Default-deny (no capability matched → `ToolNotAllowed`)
    ///
    /// # Errors
    ///
    /// Returns a [`PolicyViolation`] describing *why* the call was denied:
    /// - `ToolExplicitlyDenied` — `tool_name` is in `deny_list`
    /// - `ToolNotAllowed` — no capability matches `tool_name`
    /// - `PathOutsideBoundary` / `DomainNotAllowed` — capability constraint violation
    ///
    /// # Security
    ///
    /// This method is called by [`crate::domain::seal_session::SealSession::evaluate_call`]
    /// on **every** MCP tool invocation. It must be O(n) in capabilities and
    /// must **not** panic or silently permit on unexpected input.
    pub fn evaluate(&self, tool_name: &str, args: &Value) -> Result<(), PolicyViolation> {
        // 1. Check deny list first (explicit denies take precedence)
        if self.deny_list.contains(&tool_name.to_string()) {
            return Err(PolicyViolation::ToolExplicitlyDenied {
                tool_name: tool_name.to_string(),
            });
        }

        // 2. Check if any capability allows this call
        for capability in &self.capabilities {
            match capability.allows(tool_name, args) {
                Ok(()) => return Ok(()),
                Err(_) => continue, // Try next capability
            }
        }

        // 3. No capability matched — deny by default
        Err(PolicyViolation::ToolNotAllowed {
            tool_name: tool_name.to_string(),
            allowed_tools: self
                .capabilities
                .iter()
                .map(|c| c.tool_pattern.clone())
                .collect(),
        })
    }

    /// Validate that the given principal is allowed to use this SecurityContext (ADR-056).
    ///
    /// SecurityContext names must follow tenant-namespaced conventions:
    /// - `zaru-*` — only for consumer realm principals (any per-user tenant in the consumer realm, ADR-097)
    /// - `tenant-{slug}-*` — only for the matching enterprise tenant
    /// - `aegis-system-*` — only for system realm principals
    /// - `aegis-tenant-*` — only for tenant realm principals (security-audits/014)
    /// - Legacy bare names (no recognised prefix) are rejected outright.
    ///
    /// The `realm` parameter classifies the authenticated principal's OIDC realm
    /// and is the authoritative signal for the `zaru-*` and `aegis-system-*`
    /// prefixes. The `tenant_id` is still used for the `tenant-{slug}-*` prefix
    /// because the slug is encoded in the context name itself.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error string describing the ownership violation.
    pub fn validate_tenant_ownership(
        &self,
        tenant_id: &TenantId,
        realm: &RealmKind,
    ) -> Result<(), String> {
        validate_context_ownership(&self.name, tenant_id, realm)
    }
}

/// Validate that a SecurityContext name is owned by the requesting principal (ADR-056).
///
/// This is a free function so it can be called before the `SecurityContext` is
/// loaded from the repository (e.g. to fail fast on obviously-wrong names).
///
/// # Rules
///
/// 1. `zaru-*` → requires `realm == RealmKind::Consumer`. Per ADR-056 these
///    tier contexts are global and orthogonal to the per-user tenant slug
///    introduced by ADR-097, so the predicate is realm membership rather than
///    a literal tenant slug match.
/// 2. `tenant-{slug}-{name}` → requires `{slug}` to be `tenant_id`, where
///    `{name}` is one hyphen-free word and `{slug}`, which may contain
///    hyphens, everything before it. The slug is encoded in the name;
///    matching against `tenant_id` is the correct check regardless of realm
///    classification.
/// 3. `aegis-system-*` → requires `realm == RealmKind::System`.
/// 4. `aegis-tenant-*` → requires `realm == RealmKind::Tenant { .. }`: the
///    tenant users' context (AEGIS security-audits/014), the same for every
///    tenant realm; its tools are tenant-scoped by the call's tenant.
/// 5. Any other prefix → rejected as a legacy bare name.
pub fn validate_context_ownership(
    context_name: &str,
    tenant_id: &TenantId,
    realm: &RealmKind,
) -> Result<(), String> {
    if context_name.starts_with("zaru-") {
        if !matches!(realm, RealmKind::Consumer) {
            return Err(format!(
                "SecurityContext '{}' uses the 'zaru-' prefix which is reserved for consumer \
                 realm principals, but the requesting principal is in realm '{:?}' (tenant '{}')",
                context_name,
                realm,
                tenant_id.as_str()
            ));
        }
        return Ok(());
    }

    if let Some(rest) = context_name.strip_prefix("tenant-") {
        // The slug is everything before the last hyphen and the context part
        // one word after it, so that a name has one owner.
        let owner = rest
            .rsplit_once('-')
            .filter(|(slug, context)| !slug.is_empty() && !context.is_empty())
            .map(|(slug, _)| slug);
        if owner != Some(tenant_id.as_str()) {
            return Err(format!(
                "SecurityContext '{}' uses the 'tenant-' prefix but is not the requesting \
                 tenant's: expected 'tenant-{}-<name>' with a hyphen-free <name>",
                context_name,
                tenant_id.as_str(),
            ));
        }
        return Ok(());
    }

    if context_name.starts_with("aegis-system-") {
        if !matches!(realm, RealmKind::System) {
            return Err(format!(
                "SecurityContext '{}' uses the 'aegis-system-' prefix which is reserved for \
                 system realm principals, but the requesting principal is in realm '{:?}' (tenant '{}')",
                context_name,
                realm,
                tenant_id.as_str()
            ));
        }
        return Ok(());
    }

    if context_name.starts_with(TENANT_USER_CONTEXT_PREFIX) {
        if !matches!(realm, RealmKind::Tenant { .. }) {
            return Err(format!(
                "SecurityContext '{}' uses the '{}' prefix which is reserved for \
                 tenant realm principals, but the requesting principal is in realm '{:?}' (tenant '{}')",
                context_name,
                TENANT_USER_CONTEXT_PREFIX,
                realm,
                tenant_id.as_str()
            ));
        }
        return Ok(());
    }

    Err(format!(
        "SecurityContext '{}' does not follow the required tenant-namespaced naming convention. \
         Context names must start with 'zaru-', 'tenant-{{slug}}-', 'aegis-system-', or 'aegis-tenant-'",
        context_name
    ))
}

/// The prefix of the security contexts tenant users (a `tenant-{slug}`
/// realm's identities) are given (AEGIS security-audits/014).
pub const TENANT_USER_CONTEXT_PREFIX: &str = "aegis-tenant-";

/// The security context every tenant user is given
/// ([`crate::domain::iam::UserIdentity::to_security_context_name`]); the
/// node configuration defines its tools (AEGIS security-audits/014).
pub const TENANT_USER_CONTEXT: &str = "aegis-tenant-user";

/// Whether a call in the security context `context_name` has the
/// operator-level arguments `force` and `version` stripped (ADR-073): the
/// consumer tiers' `zaru-*` contexts and the tenant users' `aegis-tenant-*`
/// contexts (AEGIS security-audits/014). Every other context keeps them.
pub fn strips_operator_only_params(context_name: &str) -> bool {
    context_name.starts_with("zaru-") || context_name.starts_with(TENANT_USER_CONTEXT_PREFIX)
}

/// Refuse an agent manifest's `aegis-tenant-*` security context to any
/// caller that is not a tenant user (AEGIS security-audits/014): such a
/// context belongs to the tenant realms, and naming it in a manifest must not
/// put anyone else's agent in it. A call with no caller identity is refused
/// too. Every other context name is not this check's to judge.
///
/// # Errors
///
/// Returns the refusal sentence, naming the context.
pub fn refuse_tenant_context_unless_tenant_user(
    context_name: &str,
    caller: Option<&IdentityKind>,
) -> Result<(), String> {
    if !context_name.starts_with(TENANT_USER_CONTEXT_PREFIX)
        || matches!(caller, Some(IdentityKind::TenantUser { .. }))
    {
        return Ok(());
    }
    Err(format!(
        "SecurityContext '{context_name}' uses the '{TENANT_USER_CONTEXT_PREFIX}' prefix, \
         which is reserved for tenant users; the caller is not one"
    ))
}

/// The context a session is attested in when `requested` names one: a
/// consumer naming any tier's context (`zaru-free`, `zaru-pro`, …) is
/// attested in their own tier's, `zaru_tier` being the person's tier now
/// (AEGIS ADR-081, Update of 2026-12-12). The tier a client read from a
/// token, which may predate a change of plan, decides nothing. Any other
/// name, and a caller with no consumer tier, is unchanged.
pub fn attested_context_name(requested: &str, zaru_tier: Option<&ZaruTier>) -> String {
    match (ZaruTier::from_security_context_name(requested), zaru_tier) {
        (Some(_), Some(tier)) => tier.to_security_context_name().to_string(),
        _ => requested.to_string(),
    }
}

/// Validate that the principal may attest a session bound to `context_name`:
/// it owns the name ([`validate_context_ownership`]) and, for a `zaru-*`
/// name, the name is its own tier's.
///
/// A consumer's context is its tier's and no other: the records map each
/// consumer identity to exactly one context (AEGIS ADR-073 §13c,
/// `zaru_tier.security_context_name()`; ADR-041's ZaruAuthMiddleware,
/// `tier.to_security_context_name()`; ADR-071, step 4), and none lets it
/// choose another, higher or lower. `zaru_tier` is the tier of the verified
/// identity, never a value the caller wrote; a consumer with no verified
/// tier is entitled to no `zaru-*` context. The `tenant-{slug}-*` and
/// `aegis-system-*` rules are [`validate_context_ownership`]'s, unchanged.
///
/// # Errors
///
/// Returns a human-readable reason for the operator's log. It names the
/// requested context and the entitled one, so it is never shown to the
/// caller.
pub fn validate_context_entitlement(
    context_name: &str,
    tenant_id: &TenantId,
    realm: &RealmKind,
    zaru_tier: Option<&ZaruTier>,
) -> Result<(), String> {
    validate_context_ownership(context_name, tenant_id, realm)?;
    if context_name.starts_with("zaru-") {
        let entitled = zaru_tier.map(ZaruTier::to_security_context_name);
        if entitled != Some(context_name) {
            return Err(format!(
                "SecurityContext '{}' is not the requesting consumer's own tier context \
                 (entitled: {}; tenant '{}')",
                context_name,
                entitled.unwrap_or("none: no verified tier"),
                tenant_id.as_str()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A consumer naming any tier's context is attested in their own tier's;
    /// any other name, and a caller with no tier, is unchanged.
    #[test]
    fn a_consumer_is_attested_in_their_own_tiers_context() {
        assert_eq!(
            attested_context_name("zaru-free", Some(&ZaruTier::Business)),
            "zaru-business"
        );
        assert_eq!(
            attested_context_name("zaru-enterprise", Some(&ZaruTier::Free)),
            "zaru-free"
        );
        assert_eq!(
            attested_context_name("aegis-system-operator", Some(&ZaruTier::Pro)),
            "aegis-system-operator"
        );
        assert_eq!(attested_context_name("zaru-pro", None), "zaru-pro");
    }
    use serde_json::json;

    #[test]
    fn a_consumer_is_entitled_to_its_own_tier_context_only() {
        let tenant = TenantId::for_consumer_user("user-1").unwrap();
        let tiers = [
            ZaruTier::Free,
            ZaruTier::Pro,
            ZaruTier::Business,
            ZaruTier::Enterprise,
        ];
        for own in &tiers {
            for asked in &tiers {
                let result = validate_context_entitlement(
                    asked.to_security_context_name(),
                    &tenant,
                    &RealmKind::Consumer,
                    Some(own),
                );
                assert_eq!(result.is_ok(), own == asked, "{own:?} asking {asked:?}");
            }
        }
        assert!(
            validate_context_entitlement("zaru-free", &tenant, &RealmKind::Consumer, None).is_err(),
            "no verified tier, no zaru context"
        );
        assert!(validate_context_entitlement(
            "zaru-nonexistent",
            &tenant,
            &RealmKind::Consumer,
            Some(&ZaruTier::Enterprise)
        )
        .is_err());
        assert!(validate_context_entitlement(
            "aegis-system-operator",
            &tenant,
            &RealmKind::Consumer,
            Some(&ZaruTier::Enterprise)
        )
        .is_err());
    }

    #[test]
    fn the_system_and_tenant_rules_are_ownerships() {
        let system = TenantId::system();
        assert!(validate_context_entitlement(
            "aegis-system-operator",
            &system,
            &RealmKind::System,
            None
        )
        .is_ok());
        let tenant = TenantId::from_realm_slug("acme-corp").unwrap();
        let realm = RealmKind::Tenant {
            slug: "acme-corp".to_string(),
        };
        assert!(
            validate_context_entitlement("tenant-acme-corp-research", &tenant, &realm, None)
                .is_ok()
        );
    }

    fn test_metadata() -> SecurityContextMetadata {
        SecurityContextMetadata {
            created_at: Utc::now(),
            updated_at: Utc::now(),
            version: 1,
        }
    }

    /// zaru ITEM-1482, ADR-040 §Environment Variable Scrubbing: the context's
    /// `cmd.run` env_var_denylist is the entries of every capability that
    /// admits `cmd.run`; another tool's capability adds none.
    #[test]
    fn cmd_run_env_var_denylist_gathers_the_cmd_run_capabilities_entries() {
        let cap = |pattern: &str, denylist: Option<Vec<&str>>| Capability {
            tool_pattern: pattern.to_string(),
            path_allowlist: None,
            command_allowlist: None,
            subcommand_allowlist: None,
            domain_allowlist: None,
            max_response_size: None,
            rate_limit: None,
            max_concurrent: None,
            env_var_denylist: denylist.map(|names| names.into_iter().map(str::to_string).collect()),
        };
        let ctx = SecurityContext {
            name: "test-ctx".to_string(),
            description: String::new(),
            capabilities: vec![
                cap("cmd.run", Some(vec!["DEPLOY_KEY"])),
                cap("cmd.*", Some(vec!["VENDOR_*"])),
                cap("fs.read", Some(vec!["FS_ONLY"])),
                cap("*", None),
            ],
            deny_list: vec![],
            metadata: test_metadata(),
        };
        assert_eq!(
            ctx.cmd_run_env_var_denylist(),
            vec!["DEPLOY_KEY".to_string(), "VENDOR_*".to_string()]
        );
    }

    #[test]
    fn test_security_context_evaluate_allowlist() {
        let ctx = SecurityContext {
            name: "test-ctx".to_string(),
            description: "Testing context".to_string(),
            capabilities: vec![Capability {
                tool_pattern: "fs.read".to_string(),
                path_allowlist: Some(vec!["/workspace".into()]),
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            }],
            deny_list: vec![],
            metadata: test_metadata(),
        };

        // Allowed
        assert!(ctx
            .evaluate("fs.read", &json!({"path": "/workspace/test.txt"}))
            .is_ok());

        // Denied by capability limits (path)
        assert!(ctx
            .evaluate("fs.read", &json!({"path": "/etc/passwd"}))
            .is_err());

        // Denied implicitly (not in capabilities)
        assert!(ctx
            .evaluate("fs.write", &json!({"path": "/workspace/test.txt"}))
            .is_err());
    }

    #[test]
    fn test_security_context_evaluate_denylist_override() {
        let ctx = SecurityContext {
            name: "test-ctx".to_string(),
            description: "Testing context".to_string(),
            capabilities: vec![Capability {
                tool_pattern: "fs.*".to_string(),
                path_allowlist: Some(vec!["/workspace".into()]),
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            }],
            // Although fs.* is allowed, fs.delete is explicitly denied
            deny_list: vec!["fs.delete".to_string()],
            metadata: test_metadata(),
        };

        // Allowed due to wildcard
        assert!(ctx
            .evaluate("fs.read", &json!({"path": "/workspace/test.txt"}))
            .is_ok());

        // Denied due to explicit deny list
        assert!(matches!(
            ctx.evaluate("fs.delete", &json!({"path": "/workspace/test.txt"})),
            Err(PolicyViolation::ToolExplicitlyDenied { .. })
        ));
    }

    #[test]
    fn test_validate_context_ownership_zaru_consumer() {
        let tenant = TenantId::consumer();
        assert!(validate_context_ownership("zaru-free", &tenant, &RealmKind::Consumer).is_ok());
        assert!(validate_context_ownership("zaru-pro", &tenant, &RealmKind::Consumer).is_ok());
    }

    #[test]
    fn test_validate_context_ownership_zaru_per_user_consumer_tenant() {
        // Regression: ADR-097 per-user tenant slugs (`u-{sub}`) must be accepted
        // for `zaru-*` SecurityContexts as long as the principal authenticated
        // against the consumer realm. Tier contexts are realm-scoped, not
        // tenant-slug-scoped (ADR-056).
        let per_user_tenant = TenantId::new("u-d7f8170035d349b6b237c391ccc19035").unwrap();
        assert!(
            validate_context_ownership("zaru-pro", &per_user_tenant, &RealmKind::Consumer).is_ok()
        );
        assert!(
            validate_context_ownership("zaru-free", &per_user_tenant, &RealmKind::Consumer).is_ok()
        );
    }

    #[test]
    fn test_validate_context_ownership_zaru_rejected_for_non_consumer_realm() {
        // Same per-user tenant slug shape, but principal authenticated against
        // a non-consumer realm — must still be rejected.
        let per_user_tenant = TenantId::new("u-d7f8170035d349b6b237c391ccc19035").unwrap();
        let realm = RealmKind::Tenant {
            slug: "acme-corp".to_string(),
        };
        assert!(validate_context_ownership("zaru-pro", &per_user_tenant, &realm).is_err());

        let tenant = TenantId::system();
        assert!(validate_context_ownership("zaru-free", &tenant, &RealmKind::System).is_err());
        let enterprise = TenantId::from_realm_slug("acme").unwrap();
        let tenant_realm = RealmKind::Tenant {
            slug: "acme".to_string(),
        };
        assert!(validate_context_ownership("zaru-pro", &enterprise, &tenant_realm).is_err());
    }

    #[test]
    fn test_validate_context_ownership_tenant_prefix_matching() {
        let tenant = TenantId::from_realm_slug("acme-corp").unwrap();
        let realm = RealmKind::Tenant {
            slug: "acme-corp".to_string(),
        };
        assert!(validate_context_ownership("tenant-acme-corp-research", &tenant, &realm).is_ok());
        assert!(validate_context_ownership("tenant-acme-corp-deploy", &tenant, &realm).is_ok());
        // Wrong tenant
        let other = TenantId::from_realm_slug("other-corp").unwrap();
        let other_realm = RealmKind::Tenant {
            slug: "other-corp".to_string(),
        };
        assert!(
            validate_context_ownership("tenant-acme-corp-research", &other, &other_realm).is_err()
        );
    }

    /// The slug in a `tenant-` name is everything before its last hyphen, and
    /// the part after it is one word that is not empty.
    #[test]
    fn the_owner_of_a_tenant_context_is_everything_before_its_last_hyphen() {
        let acme = TenantId::from_realm_slug("acme").unwrap();
        let acme_realm = RealmKind::Tenant {
            slug: "acme".to_string(),
        };
        assert!(
            validate_context_ownership("tenant-acme-corp-default", &acme, &acme_realm).is_err()
        );
        assert!(
            validate_context_entitlement("tenant-acme-corp-default", &acme, &acme_realm, None)
                .is_err()
        );
        assert!(validate_context_ownership("tenant-acme-default", &acme, &acme_realm).is_ok());
        assert!(validate_context_ownership("tenant-acme-", &acme, &acme_realm).is_err());

        let acme_corp = TenantId::from_realm_slug("acme-corp").unwrap();
        let acme_corp_realm = RealmKind::Tenant {
            slug: "acme-corp".to_string(),
        };
        assert!(validate_context_ownership(
            "tenant-acme-corp-default",
            &acme_corp,
            &acme_corp_realm
        )
        .is_ok());
    }

    #[test]
    fn test_validate_context_ownership_aegis_system() {
        let system = TenantId::system();
        assert!(
            validate_context_ownership("aegis-system-internal", &system, &RealmKind::System)
                .is_ok()
        );
        let consumer = TenantId::consumer();
        assert!(validate_context_ownership(
            "aegis-system-internal",
            &consumer,
            &RealmKind::Consumer
        )
        .is_err());
    }

    #[test]
    fn test_validate_context_ownership_rejects_legacy_bare_names() {
        let consumer = TenantId::consumer();
        assert!(
            validate_context_ownership("research-safe", &consumer, &RealmKind::Consumer).is_err()
        );
        assert!(
            validate_context_ownership("coder-unrestricted", &consumer, &RealmKind::Consumer)
                .is_err()
        );
    }

    #[test]
    fn test_security_context_permits_tool_name_uses_patterns_and_denylist() {
        let ctx = SecurityContext {
            name: "test-ctx".to_string(),
            description: "Testing context".to_string(),
            capabilities: vec![Capability {
                tool_pattern: "fs.*".to_string(),
                path_allowlist: Some(vec!["/workspace".into()]),
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            }],
            deny_list: vec!["fs.delete".to_string()],
            metadata: test_metadata(),
        };

        assert!(ctx.permits_tool_name("fs.read"));
        assert!(!ctx.permits_tool_name("fs.delete"));
        assert!(!ctx.permits_tool_name("cmd.run"));
    }

    /// A family is admitted by a wildcard over it, or by an exact name in
    /// it that is not denied; a family no capability reaches is not.
    #[test]
    fn admits_some_tool_of_a_family_by_pattern_or_undenied_name() {
        let capability = |pattern: &str| Capability {
            tool_pattern: pattern.to_string(),
            path_allowlist: None,
            command_allowlist: None,
            subcommand_allowlist: None,
            domain_allowlist: None,
            max_response_size: None,
            rate_limit: None,
            max_concurrent: None,
            env_var_denylist: None,
        };
        let ctx = SecurityContext {
            name: "zaru-test".to_string(),
            description: "Testing context".to_string(),
            capabilities: vec![
                capability("github.*"),
                capability("mail.reply"),
                capability("calendar.list"),
            ],
            deny_list: vec!["calendar.list".to_string()],
            metadata: test_metadata(),
        };
        let wrong: Vec<(&str, bool)> = [
            ("github", true),
            ("mail", true),
            ("calendar", false),
            ("nuclear-notes", false),
        ]
        .into_iter()
        .filter(|(family, admitted)| ctx.admits_some_tool_of(family) != *admitted)
        .collect();
        assert!(wrong.is_empty(), "families answered wrongly: {wrong:?}");
    }

    /// The identity kinds the tenant context checks are asked about
    /// (AEGIS security-audits/014).
    fn consumer_kind() -> IdentityKind {
        IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Enterprise,
            tenant_id: TenantId::for_consumer_user("user-1").unwrap(),
        }
    }

    fn tenant_user_kind() -> IdentityKind {
        IdentityKind::TenantUser {
            tenant_slug: "acme".to_string(),
        }
    }

    fn operator_kind() -> IdentityKind {
        IdentityKind::Operator {
            aegis_role: crate::domain::iam::AegisRole::Operator,
        }
    }

    fn service_account_kind() -> IdentityKind {
        IdentityKind::ServiceAccount {
            client_id: "aegis-temporal-worker".to_string(),
        }
    }

    #[test]
    fn a_tenant_user_context_strips_force_and_version() {
        assert!(strips_operator_only_params("aegis-tenant-user"));
        assert!(strips_operator_only_params(&format!(
            "{TENANT_USER_CONTEXT_PREFIX}other"
        )));
    }

    /// Guard: the zaru-* contexts still strip them, and the operator's and
    /// every other context still keep them.
    #[test]
    fn zaru_contexts_still_strip_and_other_contexts_still_keep_force_and_version() {
        for tier in ["zaru-free", "zaru-pro", "zaru-business", "zaru-enterprise"] {
            assert!(strips_operator_only_params(tier), "{tier}");
        }
        for other in [
            "aegis-system-operator",
            "aegis-system-agent-runtime",
            "tenant-acme-research",
            "test",
        ] {
            assert!(!strips_operator_only_params(other), "{other}");
        }
    }

    #[test]
    fn the_tenant_context_is_refused_to_every_caller_but_a_tenant_user() {
        for caller in [
            Some(consumer_kind()),
            Some(operator_kind()),
            Some(service_account_kind()),
            None,
        ] {
            let refusal =
                refuse_tenant_context_unless_tenant_user("aegis-tenant-user", caller.as_ref())
                    .expect_err("only a tenant user may have the tenant context");
            assert!(refusal.contains("aegis-tenant-user"), "{refusal}");
        }
    }

    #[test]
    fn the_tenant_context_is_accepted_for_a_tenant_user() {
        assert_eq!(
            refuse_tenant_context_unless_tenant_user(
                "aegis-tenant-user",
                Some(&tenant_user_kind())
            ),
            Ok(())
        );
    }

    /// Guard: the check judges only aegis-tenant-* names.
    #[test]
    fn the_tenant_context_check_leaves_every_other_context_alone() {
        for name in ["zaru-pro", "aegis-system-operator", "tenant-acme-research"] {
            assert_eq!(
                refuse_tenant_context_unless_tenant_user(name, Some(&consumer_kind())),
                Ok(()),
                "{name}"
            );
            assert_eq!(refuse_tenant_context_unless_tenant_user(name, None), Ok(()));
        }
    }

    /// AEGIS security-audits/014: the tenant users' context is owned by the
    /// tenant realms and by no other.
    #[test]
    fn the_tenant_context_is_owned_by_a_tenant_user_and_refused_to_a_consumer() {
        let tenant = TenantId::new("acme".to_string()).unwrap();
        let realm = RealmKind::Tenant {
            slug: "acme".to_string(),
        };
        assert_eq!(
            validate_context_ownership(TENANT_USER_CONTEXT, &tenant, &realm),
            Ok(())
        );

        let consumer = TenantId::for_consumer_user("user-1").unwrap();
        let refusal =
            validate_context_ownership(TENANT_USER_CONTEXT, &consumer, &RealmKind::Consumer)
                .expect_err("a consumer does not own the tenant context");
        assert!(refusal.contains("aegis-tenant-"), "{refusal}");
        assert!(
            validate_context_entitlement(
                TENANT_USER_CONTEXT,
                &consumer,
                &RealmKind::Consumer,
                Some(&ZaruTier::Enterprise)
            )
            .is_err(),
            "nor is a consumer entitled to it"
        );
    }

    /// Guard: the system realm does not own it either.
    #[test]
    fn the_tenant_context_is_refused_to_the_system_realm() {
        assert!(validate_context_ownership(
            TENANT_USER_CONTEXT,
            &TenantId::system(),
            &RealmKind::System
        )
        .is_err());
    }

    /// A tenant user cannot reach `aegis.system.config` through the context
    /// it is given: production's operator context admits the tool, the
    /// tenant context, the operator's less the system tools, does not.
    #[tokio::test]
    async fn a_tenant_user_cannot_reach_aegis_system_config_via_its_context() {
        use crate::domain::iam::{IdentityKind, UserIdentity};
        use crate::domain::security_context::SecurityContextRepository;
        use crate::infrastructure::security_context::InMemorySecurityContextRepository;

        let context = |name: &str, tools: &[&str]| SecurityContext {
            name: name.to_string(),
            description: String::new(),
            capabilities: tools
                .iter()
                .map(|tool| Capability {
                    tool_pattern: tool.to_string(),
                    path_allowlist: None,
                    command_allowlist: None,
                    subcommand_allowlist: None,
                    domain_allowlist: None,
                    max_response_size: None,
                    rate_limit: None,
                    max_concurrent: None,
                    env_var_denylist: None,
                })
                .collect(),
            deny_list: vec![],
            metadata: SecurityContextMetadata {
                created_at: Utc::now(),
                updated_at: Utc::now(),
                version: 1,
            },
        };
        let repo = InMemorySecurityContextRepository::new();
        repo.save(context(
            "aegis-system-operator",
            &[
                "aegis.agent.list",
                "aegis.system.info",
                "aegis.system.config",
            ],
        ))
        .await
        .unwrap();
        repo.save(context(TENANT_USER_CONTEXT, &["aegis.agent.list"]))
            .await
            .unwrap();

        let tenant_user = UserIdentity {
            sub: "u-1".to_string(),
            realm_slug: "tenant-acme".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::TenantUser {
                tenant_slug: "acme".to_string(),
            },
        };
        let given = repo
            .find_by_name(&tenant_user.to_security_context_name())
            .await
            .unwrap()
            .expect("the tenant user's context is defined");
        assert_eq!(given.name, TENANT_USER_CONTEXT);
        assert!(given.evaluate("aegis.system.config", &json!({})).is_err());
        assert!(given.evaluate("aegis.system.info", &json!({})).is_err());
        assert!(given.evaluate("aegis.agent.list", &json!({})).is_ok());
    }
}
