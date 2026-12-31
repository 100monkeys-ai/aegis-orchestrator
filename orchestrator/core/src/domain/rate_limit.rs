// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Rate Limiting Domain Model (ADR-072)
//!
//! Platform-wide rate limiting across five resource types with multi-window
//! enforcement and a three-level override hierarchy:
//! `ZaruTier defaults < Tenant overrides < User overrides`.

use std::collections::HashMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::domain::iam::{UserIdentity, ZaruTier};
use crate::domain::tenant::TenantId;

// ---------------------------------------------------------------------------
// Value Objects
// ---------------------------------------------------------------------------

/// Time-window buckets for rate limiting.
///
/// Each bucket is a fixed window of [`RateLimitBucket::window_seconds`]: it
/// opens at the first charge after the previous window's close and closes
/// one window length later. Every charge inside it counts against the limit;
/// at the close the count is zero, and the next charge opens the next
/// window. The reset a person is shown is the window's close, fixed from the
/// moment the window opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RateLimitBucket {
    PerMinute,
    Hourly,
    Daily,
    Weekly,
    Monthly,
}

impl RateLimitBucket {
    pub fn window_seconds(self) -> u64 {
        match self {
            Self::PerMinute => 60,
            Self::Hourly => 3_600,
            Self::Daily => 86_400,
            Self::Weekly => 604_800,
            Self::Monthly => 2_592_000,
        }
    }
}

/// Resource types subject to rate limiting.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RateLimitResourceType {
    SealToolCall { tool_pattern: String },
    AgentExecution,
    WorkflowExecution,
    LlmCall,
    LlmToken,
}

/// A single rate limit for one time window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitWindow {
    pub limit: u64,
    pub window_seconds: u64,
    pub burst: Option<u64>,
}

/// Complete rate limit policy for a resource type across all time windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateLimitPolicy {
    pub resource_type: RateLimitResourceType,
    pub windows: HashMap<RateLimitBucket, RateLimitWindow>,
}

/// Counter key scope for rate limiting.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RateLimitScope {
    /// Per-user bucket. The `tenant_id` namespaces the bucket so that two
    /// users with the same `user_id` in different tenants do not collide
    /// (audit 002 §4.15). NEVER drop `tenant_id` — without it, a noisy
    /// consumer would exhaust an enterprise tenant's quota.
    User {
        tenant_id: TenantId,
        user_id: String,
    },
    Tenant {
        tenant_id: TenantId,
    },
}

/// Result of a rate limit evaluation.
#[derive(Debug, Clone)]
pub struct RateLimitDecision {
    pub allowed: bool,
    pub resource_type: RateLimitResourceType,
    pub scope: RateLimitScope,
    pub exhausted_bucket: Option<RateLimitBucket>,
    /// On a refusal, the seconds until the exhausted bucket's window closes.
    pub retry_after_seconds: Option<u64>,
    pub remaining: HashMap<RateLimitBucket, u64>,
}

/// A start refused because a rate-limit window is exhausted (AEGIS ADR-072
/// §9). A service answers it as its error, so a transport reads the limit
/// from it rather than from the sentence: REST answers 429 with
/// `Retry-After` and the `X-RateLimit-*` headers, and a body naming the
/// resource, the window and the retry time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitExceeded {
    pub resource_type: RateLimitResourceType,
    pub scope: RateLimitScope,
    /// The window that refused, when the enforcer names one.
    pub bucket: Option<RateLimitBucket>,
    /// That window's limit.
    pub limit: u64,
    /// What that window has left.
    pub remaining: u64,
    /// Seconds until that window closes.
    pub retry_after_seconds: u64,
}

impl RateLimitExceeded {
    /// The refusal `decision` makes under `policy`. Without a retry time from
    /// the enforcer, the refusing window's length bounds it (a window closes
    /// at most one length after it opens), and the shortest window's when
    /// none is named.
    pub fn from_decision(decision: &RateLimitDecision, policy: &RateLimitPolicy) -> Self {
        let bucket = decision.exhausted_bucket;
        let window = bucket.and_then(|b| policy.windows.get(&b));
        Self {
            resource_type: decision.resource_type.clone(),
            scope: decision.scope.clone(),
            bucket,
            limit: window.map(|w| w.limit).unwrap_or(0),
            remaining: bucket
                .and_then(|b| decision.remaining.get(&b).copied())
                .unwrap_or(0),
            retry_after_seconds: decision
                .retry_after_seconds
                .or_else(|| bucket.map(RateLimitBucket::window_seconds))
                .unwrap_or_else(|| RateLimitBucket::PerMinute.window_seconds()),
        }
    }

    /// The resource's name in an answer: `agent_execution`,
    /// `workflow_execution`, `seal_tool_call`, `llm_call` or `llm_token`.
    pub fn resource_name(&self) -> &'static str {
        match &self.resource_type {
            RateLimitResourceType::SealToolCall { .. } => "seal_tool_call",
            RateLimitResourceType::AgentExecution => "agent_execution",
            RateLimitResourceType::WorkflowExecution => "workflow_execution",
            RateLimitResourceType::LlmCall => "llm_call",
            RateLimitResourceType::LlmToken => "llm_token",
        }
    }

    /// The refusing window's name: `per_minute`, `hourly`, `daily`,
    /// `weekly` or `monthly`.
    pub fn window_name(&self) -> Option<&'static str> {
        self.bucket.map(|bucket| match bucket {
            RateLimitBucket::PerMinute => "per_minute",
            RateLimitBucket::Hourly => "hourly",
            RateLimitBucket::Daily => "daily",
            RateLimitBucket::Weekly => "weekly",
            RateLimitBucket::Monthly => "monthly",
        })
    }
}

/// Whose count a refusal's sentence is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitHolder {
    Person,
    Workspace,
}

/// `seconds` as a person says a wait, rounded up so it is never too short.
pub fn wait_words(seconds: u64) -> String {
    let (n, unit) = match seconds {
        0..=59 => (seconds.max(1), "second"),
        60..=5_400 => (seconds.div_ceil(60), "minute"),
        5_401..=172_800 => (seconds.div_ceil(3_600), "hour"),
        _ => (seconds.div_ceil(86_400), "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// What a refusal adds of the lowest plan that allows more, and, in a team,
/// who can change its plan.
pub(crate) fn next_plan_words(next: Option<(&'static str, u64)>, team: bool) -> String {
    match next {
        Some((plan, allowed)) if team => format!(
            " The {plan} plan allows {}, and an Owner of the team can change its plan.",
            grouped(allowed)
        ),
        Some((plan, allowed)) => format!(" The {plan} plan allows {}.", grouped(allowed)),
        None => String::new(),
    }
}

/// `12,345,678`.
pub(crate) fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// What a limit's refusal says to the person it stops: which limit is
/// reached, with its number, and when to come back. A limit or a window that
/// is not known is left out. It names no tenant and no user.
pub fn limit_sentence(
    holder: LimitHolder,
    what: &str,
    window: Option<RateLimitBucket>,
    limit: u64,
    retry_after_seconds: u64,
) -> String {
    let wait = wait_words(retry_after_seconds);
    let per = match window {
        Some(RateLimitBucket::PerMinute) => "a minute",
        Some(RateLimitBucket::Hourly) => "an hour",
        Some(RateLimitBucket::Daily) => "a day",
        Some(RateLimitBucket::Weekly) => "a week",
        Some(RateLimitBucket::Monthly) => "in 30 days",
        None => return format!("Rate limit exceeded for {what}. Try again in {wait}."),
    };
    let whose = match holder {
        LimitHolder::Person => "your",
        LimitHolder::Workspace => "this workspace's",
    };
    format!(
        "Rate limit exceeded: {whose} limit of {what} {per} ({}) is reached. Try again in {wait}.",
        grouped(limit)
    )
}

impl RateLimitExceeded {
    fn holder(&self) -> LimitHolder {
        match &self.scope {
            RateLimitScope::Tenant { .. } => LimitHolder::Workspace,
            RateLimitScope::User { .. } => LimitHolder::Person,
        }
    }

    /// Whether a team's count ran out, whose plan its Owner decides.
    fn is_team(&self) -> bool {
        matches!(&self.scope, RateLimitScope::Tenant { tenant_id } if tenant_id.is_team())
    }

    /// The lowest plan whose table allows more than this limit in the same
    /// window, with what it allows: a team's plans begin at Business. `None`
    /// on the highest plan, and where the tables name no such limit.
    pub fn next_plan(&self) -> Option<(&'static str, u64)> {
        let bucket = self.bucket?;
        let plans = [
            (ZaruTier::Pro, "Pro"),
            (ZaruTier::Business, "Business"),
            (ZaruTier::Enterprise, "Enterprise"),
        ];
        plans
            .into_iter()
            .skip(usize::from(self.is_team()))
            .find_map(|(tier, name)| {
                let allowed = tier_defaults(&tier)
                    .into_iter()
                    .find(|policy| policy.resource_type == self.resource_type)?
                    .windows
                    .get(&bucket)?
                    .limit;
                (allowed > self.limit).then_some((name, allowed))
            })
    }

    /// The refusal as the fields of an answer (ADR-072 §9), as of `now`.
    pub fn answer_fields(&self, now: chrono::DateTime<chrono::Utc>) -> serde_json::Value {
        let resets_at = i64::try_from(self.retry_after_seconds)
            .ok()
            .and_then(chrono::Duration::try_seconds)
            .and_then(|wait| now.checked_add_signed(wait))
            .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        serde_json::json!({
            "code": "rate_limited",
            "resource_type": self.resource_name(),
            "bucket": self.window_name(),
            "limit": self.limit,
            "remaining": self.remaining,
            "retry_after_seconds": self.retry_after_seconds,
            "resets_at": resets_at,
            "holder": match self.holder() {
                LimitHolder::Person => "person",
                LimitHolder::Workspace => "workspace",
            },
            "team": self.is_team(),
            "next_plan": self
                .next_plan()
                .map(|(name, limit)| serde_json::json!({ "name": name, "limit": limit })),
        })
    }
}

impl std::fmt::Display for RateLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match &self.resource_type {
            RateLimitResourceType::SealToolCall { tool_pattern } => {
                format!("calls of {tool_pattern}")
            }
            RateLimitResourceType::AgentExecution => "agent runs".to_string(),
            RateLimitResourceType::WorkflowExecution => "workflow runs".to_string(),
            RateLimitResourceType::LlmCall => "model calls".to_string(),
            RateLimitResourceType::LlmToken => "model tokens".to_string(),
        };
        f.write_str(&limit_sentence(
            self.holder(),
            &what,
            self.bucket,
            self.limit,
            self.retry_after_seconds,
        ))?;
        // A wait of a minute is no reason to change a plan.
        if self.bucket == Some(RateLimitBucket::PerMinute) {
            return Ok(());
        }
        f.write_str(&next_plan_words(self.next_plan(), self.is_team()))
    }
}

impl std::error::Error for RateLimitExceeded {}

/// A start or a call refused because its rate limit could not be checked:
/// the policy did not resolve, or the counter store failed
/// (aegis-architecture ITEM-297). A limit DEC-72 CLAUSE-675 places at a start
/// or a call fails closed there, never open, since CLAUSE-672 lets nothing
/// through an exhausted window and an unchecked one may be exhausted. The
/// refusal is retryable: REST answers it 503 with `Retry-After`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RateLimitUnchecked {
    pub resource_type: RateLimitResourceType,
    pub scope: RateLimitScope,
    /// Seconds after which the start or the call may be tried again.
    pub retry_after_seconds: u64,
}

/// How long a refusal of an unchecked limit asks the caller to wait.
pub const RATE_LIMIT_UNCHECKED_RETRY_SECONDS: u64 = 5;

impl RateLimitUnchecked {
    pub fn new(resource_type: RateLimitResourceType, scope: RateLimitScope) -> Self {
        Self {
            resource_type,
            scope,
            retry_after_seconds: RATE_LIMIT_UNCHECKED_RETRY_SECONDS,
        }
    }

    /// The resource's name in an answer, as [`RateLimitExceeded::resource_name`].
    pub fn resource_name(&self) -> &'static str {
        match &self.resource_type {
            RateLimitResourceType::SealToolCall { .. } => "seal_tool_call",
            RateLimitResourceType::AgentExecution => "agent_execution",
            RateLimitResourceType::WorkflowExecution => "workflow_execution",
            RateLimitResourceType::LlmCall => "llm_call",
            RateLimitResourceType::LlmToken => "llm_token",
        }
    }
}

impl std::fmt::Display for RateLimitUnchecked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Read by a person (Jeshua, Q-23): whose limit it was is in the log.
        f.write_str("This could not be started just now. Try again in a moment.")
    }
}

impl std::error::Error for RateLimitUnchecked {}

/// Source of a resolved rate limit policy (for audit/debug).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RateLimitPolicySource {
    TierDefault { tier: ZaruTier },
    TenantOverride { tenant_id: TenantId },
    UserOverride { user_id: String },
}

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, thiserror::Error)]
pub enum RateLimitError {
    #[error("policy resolution failed: {0}")]
    PolicyResolutionFailed(String),
    #[error("enforcement failed: {0}")]
    EnforcementFailed(String),
    #[error("storage error: {0}")]
    StorageError(String),
}

// ---------------------------------------------------------------------------
// Domain Service Traits
// ---------------------------------------------------------------------------

/// Resolves the effective rate limit policy by walking the override hierarchy.
#[async_trait]
pub trait RateLimitPolicyResolver: Send + Sync {
    async fn resolve_policy(
        &self,
        identity: &UserIdentity,
        tenant_id: &TenantId,
        resource_type: &RateLimitResourceType,
    ) -> Result<RateLimitPolicy, RateLimitError>;
}

/// Where the policy resolver reads a consumer user's tier (ADR-072 §4,
/// step 3): the store the `zaru_tier` claim is written from, not the claim
/// an identity carries. A writer that rebuilds an identity (an execution's
/// initiating user, a schedule's stored owner) has no live claim, so the
/// claim it carries is a guess; the store holds the subscriber's tier.
#[async_trait]
pub trait ConsumerTierSource: Send + Sync {
    /// The effective tier of the consumer user `sub`, or `None` when the
    /// store holds nothing for that user (no subscription and no active
    /// membership), in which case the identity's own claim stands.
    async fn consumer_tier(&self, sub: &str) -> Result<Option<ZaruTier>, RateLimitError>;
}

/// Where the policy resolver reads the tier of a tenant charged for its
/// own executions (ADR-072 §1/2: agent and workflow executions are limited
/// per tenant): the tier the tenant's quotas are held to
/// (`crate::application::tenant_quota::quota_tier`), so a Free person's
/// own tenant is held to Free whoever starts the execution in it, a
/// workflow's agent state the Temporal worker starts included.
#[async_trait]
pub trait TenantTierSource: Send + Sync {
    /// The tier `tenant_id` is held to; the platform's own tenants
    /// (`aegis-system`, `zaru-consumer`) answer Enterprise, which is
    /// ADR-072's highest table.
    async fn tenant_tier(&self, tenant_id: &TenantId) -> Result<ZaruTier, RateLimitError>;
}

/// Enforces rate limits by checking and atomically incrementing counters.
#[async_trait]
pub trait RateLimitEnforcer: Send + Sync {
    async fn check_and_increment(
        &self,
        scope: &RateLimitScope,
        policy: &RateLimitPolicy,
        cost: u64,
    ) -> Result<RateLimitDecision, RateLimitError>;

    /// Take back a charge of `cost` that [`Self::check_and_increment`] made
    /// at `charged_at`, because what it paid for never began. It leaves each
    /// stored window it was made in, and no window opened since. The
    /// per-minute window keeps it: that one limits how often a caller tries.
    async fn give_back(
        &self,
        scope: &RateLimitScope,
        policy: &RateLimitPolicy,
        cost: u64,
        charged_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), RateLimitError>;

    async fn remaining(
        &self,
        scope: &RateLimitScope,
        policy: &RateLimitPolicy,
    ) -> Result<HashMap<RateLimitBucket, u64>, RateLimitError>;

    /// Store one report of usage already spent elsewhere: each `(policy,
    /// cost)` in every stored window of its policy for `scope`, without
    /// comparing it against the limit, and the report's receipt under
    /// `idempotency_key`, all or none. A report whose receipt is already
    /// stored is not charged again, and the answer is `false`; a report
    /// charged now answers `true`. The per-minute window is counted in
    /// memory by the process that charges it, and a record neither charges
    /// nor stores it.
    async fn record_report(
        &self,
        scope: &RateLimitScope,
        charges: &[(&RateLimitPolicy, u64)],
        idempotency_key: &str,
    ) -> Result<bool, RateLimitError>;
}

// ---------------------------------------------------------------------------
// Tier Defaults (ADR-072)
// ---------------------------------------------------------------------------

/// Returns the default rate limit policies for the given ZaruTier.
pub fn tier_defaults(tier: &ZaruTier) -> Vec<RateLimitPolicy> {
    match tier {
        ZaruTier::Free => free_defaults(),
        ZaruTier::Pro => pro_defaults(),
        ZaruTier::Business => business_defaults(),
        ZaruTier::Enterprise => enterprise_defaults(),
    }
}

fn win(bucket: RateLimitBucket, limit: u64) -> (RateLimitBucket, RateLimitWindow) {
    (
        bucket,
        RateLimitWindow {
            limit,
            window_seconds: bucket.window_seconds(),
            burst: None,
        },
    )
}

fn full_windows(
    per_min: u64,
    hourly: u64,
    daily: u64,
    weekly: u64,
    monthly: u64,
) -> HashMap<RateLimitBucket, RateLimitWindow> {
    HashMap::from([
        win(RateLimitBucket::PerMinute, per_min),
        win(RateLimitBucket::Hourly, hourly),
        win(RateLimitBucket::Daily, daily),
        win(RateLimitBucket::Weekly, weekly),
        win(RateLimitBucket::Monthly, monthly),
    ])
}

fn per_minute_only(limit: u64) -> HashMap<RateLimitBucket, RateLimitWindow> {
    HashMap::from([win(RateLimitBucket::PerMinute, limit)])
}

fn hourly_only(limit: u64) -> HashMap<RateLimitBucket, RateLimitWindow> {
    HashMap::from([win(RateLimitBucket::Hourly, limit)])
}

fn mk_policy(
    resource_type: RateLimitResourceType,
    windows: HashMap<RateLimitBucket, RateLimitWindow>,
) -> RateLimitPolicy {
    RateLimitPolicy {
        resource_type,
        windows,
    }
}

fn discovery_search_policies(searches_per_hour: u64) -> Vec<RateLimitPolicy> {
    vec![
        mk_policy(
            RateLimitResourceType::SealToolCall {
                tool_pattern: "aegis.agent.search".into(),
            },
            hourly_only(searches_per_hour),
        ),
        mk_policy(
            RateLimitResourceType::SealToolCall {
                tool_pattern: "aegis.workflow.search".into(),
            },
            hourly_only(searches_per_hour),
        ),
    ]
}

/// The tool list and search, held to `calls_per_hour` each (ADR-077 §7).
fn tool_discovery_policies(calls_per_hour: u64) -> Vec<RateLimitPolicy> {
    ["aegis.tools.list", "aegis.tools.search"]
        .into_iter()
        .map(|tool| {
            mk_policy(
                RateLimitResourceType::SealToolCall {
                    tool_pattern: tool.into(),
                },
                hourly_only(calls_per_hour),
            )
        })
        .collect()
}

fn seal_policies(fs: u64, web_search: u64, other: u64) -> Vec<RateLimitPolicy> {
    vec![
        mk_policy(
            RateLimitResourceType::SealToolCall {
                tool_pattern: "fs_*".into(),
            },
            per_minute_only(fs),
        ),
        mk_policy(
            RateLimitResourceType::SealToolCall {
                tool_pattern: "web_search".into(),
            },
            per_minute_only(web_search),
        ),
        mk_policy(
            RateLimitResourceType::SealToolCall {
                tool_pattern: "*".into(),
            },
            per_minute_only(other),
        ),
    ]
}

fn free_defaults() -> Vec<RateLimitPolicy> {
    let mut p = vec![
        mk_policy(
            RateLimitResourceType::AgentExecution,
            full_windows(3, 5, 20, 80, 100),
        ),
        mk_policy(
            RateLimitResourceType::WorkflowExecution,
            full_windows(2, 3, 10, 40, 50),
        ),
        mk_policy(
            RateLimitResourceType::LlmCall,
            full_windows(20, 100, 500, 2_500, 5_000),
        ),
        mk_policy(
            RateLimitResourceType::LlmToken,
            full_windows(20_000, 100_000, 500_000, 2_500_000, 5_000_000),
        ),
    ];
    p.extend(seal_policies(60, 20, 30));
    p.extend(discovery_search_policies(30));
    p.extend(tool_discovery_policies(60));
    p
}

fn pro_defaults() -> Vec<RateLimitPolicy> {
    let mut p = vec![
        mk_policy(
            RateLimitResourceType::AgentExecution,
            full_windows(10, 50, 200, 1_000, 2_000),
        ),
        mk_policy(
            RateLimitResourceType::WorkflowExecution,
            full_windows(5, 25, 100, 500, 1_000),
        ),
        mk_policy(
            RateLimitResourceType::LlmCall,
            full_windows(60, 500, 3_000, 15_000, 30_000),
        ),
        mk_policy(
            RateLimitResourceType::LlmToken,
            full_windows(100_000, 500_000, 3_000_000, 15_000_000, 30_000_000),
        ),
    ];
    p.extend(seal_policies(300, 60, 120));
    p.extend(discovery_search_policies(300));
    p.extend(tool_discovery_policies(300));
    p
}

fn business_defaults() -> Vec<RateLimitPolicy> {
    let mut p = vec![
        mk_policy(
            RateLimitResourceType::AgentExecution,
            full_windows(30, 200, 1_000, 5_000, 10_000),
        ),
        mk_policy(
            RateLimitResourceType::WorkflowExecution,
            full_windows(15, 100, 500, 2_500, 5_000),
        ),
        mk_policy(
            RateLimitResourceType::LlmCall,
            full_windows(200, 2_000, 15_000, 75_000, 150_000),
        ),
        mk_policy(
            RateLimitResourceType::LlmToken,
            full_windows(500_000, 2_500_000, 15_000_000, 75_000_000, 150_000_000),
        ),
    ];
    p.extend(seal_policies(600, 200, 300));
    p.extend(discovery_search_policies(1_000));
    p.extend(tool_discovery_policies(1_000));
    p
}

fn enterprise_defaults() -> Vec<RateLimitPolicy> {
    let mut p = vec![
        mk_policy(
            RateLimitResourceType::AgentExecution,
            full_windows(100, 1_000, 10_000, 50_000, 200_000),
        ),
        mk_policy(
            RateLimitResourceType::WorkflowExecution,
            full_windows(50, 500, 5_000, 25_000, 100_000),
        ),
        mk_policy(
            RateLimitResourceType::LlmCall,
            full_windows(500, 10_000, 100_000, 500_000, 1_000_000),
        ),
        mk_policy(
            RateLimitResourceType::LlmToken,
            full_windows(
                2_000_000,
                10_000_000,
                100_000_000,
                500_000_000,
                1_000_000_000,
            ),
        ),
    ];
    p.extend(seal_policies(1_200, 500, 600));
    p.extend(discovery_search_policies(5_000));
    p.extend(tool_discovery_policies(5_000));
    p
}

/// A resolver and an enforcer for tests of a start an exhausted window
/// refuses (AEGIS ADR-072 §9).
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// One policy for every resource: 10 a minute.
    pub(crate) struct TenAMinute;

    #[async_trait]
    impl RateLimitPolicyResolver for TenAMinute {
        async fn resolve_policy(
            &self,
            _identity: &UserIdentity,
            _tenant_id: &TenantId,
            resource_type: &RateLimitResourceType,
        ) -> Result<RateLimitPolicy, RateLimitError> {
            Ok(RateLimitPolicy {
                resource_type: resource_type.clone(),
                windows: HashMap::from([(
                    RateLimitBucket::PerMinute,
                    RateLimitWindow {
                        limit: 10,
                        window_seconds: 60,
                        burst: None,
                    },
                )]),
            })
        }
    }

    /// Every check refused by the exhausted per-minute window, which closes
    /// in 42 seconds.
    pub(crate) struct Exhausted;

    #[async_trait]
    impl RateLimitEnforcer for Exhausted {
        async fn check_and_increment(
            &self,
            scope: &RateLimitScope,
            policy: &RateLimitPolicy,
            _cost: u64,
        ) -> Result<RateLimitDecision, RateLimitError> {
            Ok(RateLimitDecision {
                allowed: false,
                resource_type: policy.resource_type.clone(),
                scope: scope.clone(),
                exhausted_bucket: Some(RateLimitBucket::PerMinute),
                retry_after_seconds: Some(42),
                remaining: HashMap::from([(RateLimitBucket::PerMinute, 0)]),
            })
        }

        async fn give_back(
            &self,
            _scope: &RateLimitScope,
            _policy: &RateLimitPolicy,
            _cost: u64,
            _charged_at: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), RateLimitError> {
            Ok(())
        }

        async fn remaining(
            &self,
            _scope: &RateLimitScope,
            _policy: &RateLimitPolicy,
        ) -> Result<HashMap<RateLimitBucket, u64>, RateLimitError> {
            Ok(HashMap::from([(RateLimitBucket::PerMinute, 0)]))
        }

        async fn record_report(
            &self,
            _scope: &RateLimitScope,
            _charges: &[(&RateLimitPolicy, u64)],
            _idempotency_key: &str,
        ) -> Result<bool, RateLimitError> {
            Ok(false)
        }
    }

    /// An enforcer that allows every start and counts what is charged and what
    /// is given back.
    #[derive(Default)]
    pub(crate) struct Tally {
        made: std::sync::atomic::AtomicU64,
        returned: std::sync::atomic::AtomicU64,
    }

    impl Tally {
        /// The charges made, and those given back.
        pub(crate) fn counts(&self) -> (u64, u64) {
            use std::sync::atomic::Ordering::SeqCst;
            (self.made.load(SeqCst), self.returned.load(SeqCst))
        }
    }

    #[async_trait]
    impl RateLimitEnforcer for Tally {
        async fn check_and_increment(
            &self,
            scope: &RateLimitScope,
            policy: &RateLimitPolicy,
            cost: u64,
        ) -> Result<RateLimitDecision, RateLimitError> {
            self.made
                .fetch_add(cost, std::sync::atomic::Ordering::SeqCst);
            Ok(RateLimitDecision {
                allowed: true,
                resource_type: policy.resource_type.clone(),
                scope: scope.clone(),
                exhausted_bucket: None,
                retry_after_seconds: None,
                remaining: HashMap::new(),
            })
        }

        async fn give_back(
            &self,
            _scope: &RateLimitScope,
            _policy: &RateLimitPolicy,
            cost: u64,
            _charged_at: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), RateLimitError> {
            self.returned
                .fetch_add(cost, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn remaining(
            &self,
            _scope: &RateLimitScope,
            _policy: &RateLimitPolicy,
        ) -> Result<HashMap<RateLimitBucket, u64>, RateLimitError> {
            Ok(HashMap::new())
        }

        async fn record_report(
            &self,
            _scope: &RateLimitScope,
            _charges: &[(&RateLimitPolicy, u64)],
            _idempotency_key: &str,
        ) -> Result<bool, RateLimitError> {
            Ok(false)
        }
    }

    /// The typed refusal in `e`'s chain, if the start answered one.
    pub(crate) fn refusal_in(e: &anyhow::Error) -> Option<&RateLimitExceeded> {
        e.chain()
            .find_map(|cause| cause.downcast_ref::<RateLimitExceeded>())
    }

    /// A resolver that cannot resolve any policy (aegis-architecture
    /// ITEM-297).
    pub(crate) struct Unresolvable;

    #[async_trait]
    impl RateLimitPolicyResolver for Unresolvable {
        async fn resolve_policy(
            &self,
            _identity: &UserIdentity,
            _tenant_id: &TenantId,
            _resource_type: &RateLimitResourceType,
        ) -> Result<RateLimitPolicy, RateLimitError> {
            Err(RateLimitError::PolicyResolutionFailed(
                "the overrides could not be read".to_string(),
            ))
        }
    }

    /// An enforcer whose counter store fails every check (aegis-architecture
    /// ITEM-297).
    pub(crate) struct Broken;

    #[async_trait]
    impl RateLimitEnforcer for Broken {
        async fn check_and_increment(
            &self,
            _scope: &RateLimitScope,
            _policy: &RateLimitPolicy,
            _cost: u64,
        ) -> Result<RateLimitDecision, RateLimitError> {
            Err(RateLimitError::StorageError(
                "the pool timed out".to_string(),
            ))
        }

        async fn give_back(
            &self,
            _scope: &RateLimitScope,
            _policy: &RateLimitPolicy,
            _cost: u64,
            _charged_at: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), RateLimitError> {
            Err(RateLimitError::StorageError(
                "the pool timed out".to_string(),
            ))
        }

        async fn remaining(
            &self,
            _scope: &RateLimitScope,
            _policy: &RateLimitPolicy,
        ) -> Result<HashMap<RateLimitBucket, u64>, RateLimitError> {
            Err(RateLimitError::StorageError(
                "the pool timed out".to_string(),
            ))
        }

        async fn record_report(
            &self,
            _scope: &RateLimitScope,
            _charges: &[(&RateLimitPolicy, u64)],
            _idempotency_key: &str,
        ) -> Result<bool, RateLimitError> {
            Err(RateLimitError::StorageError(
                "the pool timed out".to_string(),
            ))
        }
    }

    /// An enforcer that charges the tenant and then refuses the person: the
    /// person's limit is used up, or cannot be checked. It keeps what was
    /// charged and what was given back.
    #[derive(Default)]
    pub(crate) struct TenantThenNotThePerson {
        pub(crate) used_up: bool,
        pub(crate) charged: std::sync::Mutex<Vec<RateLimitScope>>,
        pub(crate) given_back: std::sync::Mutex<Vec<RateLimitScope>>,
    }

    #[async_trait]
    impl RateLimitEnforcer for TenantThenNotThePerson {
        async fn check_and_increment(
            &self,
            scope: &RateLimitScope,
            policy: &RateLimitPolicy,
            cost: u64,
        ) -> Result<RateLimitDecision, RateLimitError> {
            if matches!(scope, RateLimitScope::User { .. }) {
                return if self.used_up {
                    Exhausted.check_and_increment(scope, policy, cost).await
                } else {
                    Broken.check_and_increment(scope, policy, cost).await
                };
            }
            self.charged.lock().unwrap().push(scope.clone());
            Ok(RateLimitDecision {
                allowed: true,
                resource_type: policy.resource_type.clone(),
                scope: scope.clone(),
                exhausted_bucket: None,
                retry_after_seconds: None,
                remaining: HashMap::new(),
            })
        }

        async fn give_back(
            &self,
            scope: &RateLimitScope,
            _policy: &RateLimitPolicy,
            _cost: u64,
            _charged_at: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), RateLimitError> {
            self.given_back.lock().unwrap().push(scope.clone());
            Ok(())
        }

        async fn remaining(
            &self,
            _scope: &RateLimitScope,
            _policy: &RateLimitPolicy,
        ) -> Result<HashMap<RateLimitBucket, u64>, RateLimitError> {
            Ok(HashMap::new())
        }

        async fn record_report(
            &self,
            _scope: &RateLimitScope,
            _charges: &[(&RateLimitPolicy, u64)],
            _idempotency_key: &str,
        ) -> Result<bool, RateLimitError> {
            Ok(false)
        }
    }

    /// The unchecked refusal in `e`'s chain, if the start answered one.
    pub(crate) fn unchecked_in(e: &anyhow::Error) -> Option<&RateLimitUnchecked> {
        e.chain()
            .find_map(|cause| cause.downcast_ref::<RateLimitUnchecked>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_window_seconds() {
        assert_eq!(RateLimitBucket::PerMinute.window_seconds(), 60);
        assert_eq!(RateLimitBucket::Hourly.window_seconds(), 3_600);
        assert_eq!(RateLimitBucket::Daily.window_seconds(), 86_400);
        assert_eq!(RateLimitBucket::Weekly.window_seconds(), 604_800);
        assert_eq!(RateLimitBucket::Monthly.window_seconds(), 2_592_000);
    }

    /// The sentence a person reads (Jeshua, Q-23): it names no resource, no
    /// tenant and no person. Those are in the log and the refusal's fields.
    #[test]
    fn an_unchecked_start_says_to_try_again_and_names_nobody() {
        let refused = RateLimitUnchecked::new(
            RateLimitResourceType::AgentExecution,
            RateLimitScope::Tenant {
                tenant_id: TenantId::system(),
            },
        );
        assert_eq!(
            refused.to_string(),
            "This could not be started just now. Try again in a moment."
        );
        assert_eq!(refused.resource_name(), "agent_execution");
    }

    fn refused(tenant: &str, bucket: Option<RateLimitBucket>, limit: u64) -> RateLimitExceeded {
        RateLimitExceeded {
            resource_type: RateLimitResourceType::AgentExecution,
            scope: RateLimitScope::Tenant {
                tenant_id: TenantId::from_realm_slug(tenant).unwrap(),
            },
            bucket,
            limit,
            remaining: 0,
            retry_after_seconds: 2_712,
        }
    }

    /// AEGIS ADR-072 §9 (zaru ITEM-2023): the sentence says which limit is
    /// reached, with its number, when to come back and what the next plan
    /// allows, and never whose id it is.
    #[test]
    fn a_refusal_says_its_limit_its_wait_and_the_next_plan_and_no_id() {
        let own = "u-5d0f6c1e8a434f0b9c2e7b1a3e9d4c55";
        let hourly = Some(RateLimitBucket::Hourly);
        assert_eq!(
            refused(own, hourly, 5).to_string(),
            "Rate limit exceeded: this workspace's limit of agent runs an hour (5) is reached. \
             Try again in 46 minutes. The Pro plan allows 50."
        );
        assert_eq!(
            refused("t-1234", hourly, 5).to_string(),
            "Rate limit exceeded: this workspace's limit of agent runs an hour (5) is reached. \
             Try again in 46 minutes. The Business plan allows 200, and an Owner of the team \
             can change its plan."
        );
        let person = RateLimitExceeded {
            resource_type: RateLimitResourceType::LlmToken,
            scope: RateLimitScope::User {
                tenant_id: TenantId::from_realm_slug("t-1234").unwrap(),
                user_id: "5d0f6c1e-8a43-4f0b-9c2e-7b1a3e9d4c55".to_string(),
            },
            bucket: Some(RateLimitBucket::Daily),
            limit: 500_000,
            remaining: 0,
            retry_after_seconds: 7_200,
        };
        assert_eq!(
            person.to_string(),
            "Rate limit exceeded: your limit of model tokens a day (500,000) is reached. \
             Try again in 2 hours. The Pro plan allows 3,000,000."
        );
    }

    /// The numbers of the next plan are the tier tables' own; the highest
    /// plan has none above it, and a wait of a minute names no plan.
    #[test]
    fn the_next_plan_is_read_from_the_tier_tables() {
        let own = "u-5d0f6c1e8a434f0b9c2e7b1a3e9d4c55";
        let hourly = |tier: &ZaruTier| {
            tier_defaults(tier)
                .iter()
                .find(|p| p.resource_type == RateLimitResourceType::AgentExecution)
                .and_then(|p| p.windows.get(&RateLimitBucket::Hourly))
                .map(|w| w.limit)
                .unwrap()
        };
        let next = |tenant: &str, limit| {
            refused(tenant, Some(RateLimitBucket::Hourly), limit).next_plan()
        };
        let (free, pro) = (hourly(&ZaruTier::Free), hourly(&ZaruTier::Pro));
        let (business, enterprise) = (hourly(&ZaruTier::Business), hourly(&ZaruTier::Enterprise));
        assert_eq!(next(own, free), Some(("Pro", pro)));
        assert_eq!(next(own, pro), Some(("Business", business)));
        assert_eq!(next("t-1234", free), Some(("Business", business)));
        assert_eq!(next("t-1234", business), Some(("Enterprise", enterprise)));
        assert_eq!(next(own, enterprise), None);

        let burst = refused(own, Some(RateLimitBucket::PerMinute), 3).to_string();
        assert!(!burst.contains("plan"), "{burst}");
        let unnamed = refused(own, None, 0);
        assert_eq!(unnamed.next_plan(), None);
        assert_eq!(
            unnamed.to_string(),
            "Rate limit exceeded for agent runs. Try again in 46 minutes."
        );
    }

    #[test]
    fn a_wait_is_said_in_the_unit_a_person_would_use_and_never_too_short() {
        for (seconds, words) in [
            (0, "1 second"),
            (1, "1 second"),
            (42, "42 seconds"),
            (60, "1 minute"),
            (61, "2 minutes"),
            (5_400, "90 minutes"),
            (5_401, "2 hours"),
            (172_800, "48 hours"),
            (172_801, "3 days"),
            (1_058_489, "13 days"),
        ] {
            assert_eq!(wait_words(seconds), words, "{seconds}");
        }
    }

    /// What a caller reads as fields, so none has to read the sentence.
    #[test]
    fn a_refusal_answers_its_fields_and_no_id() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-23T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            refused("t-1234", Some(RateLimitBucket::Hourly), 5).answer_fields(now),
            serde_json::json!({
                "code": "rate_limited",
                "resource_type": "agent_execution",
                "bucket": "hourly",
                "limit": 5,
                "remaining": 0,
                "retry_after_seconds": 2_712,
                "resets_at": "2026-12-23T12:45:12Z",
                "holder": "workspace",
                "team": true,
                "next_plan": { "name": "Business", "limit": 200 },
            })
        );
        let own = "u-5d0f6c1e8a434f0b9c2e7b1a3e9d4c55";
        let top = refused(own, Some(RateLimitBucket::Hourly), 1_000).answer_fields(now);
        assert_eq!(top["next_plan"], serde_json::Value::Null);
        assert_eq!(top["team"], false);
        assert!(!top.to_string().contains(own), "{top}");
    }

    #[test]
    fn free_tier_has_eleven_policies() {
        let policies = tier_defaults(&ZaruTier::Free);
        assert_eq!(policies.len(), 11);
    }

    /// ADR-077 §7: the tool list and search are held to 60, 300, 1,000 and
    /// 5,000 calls an hour.
    #[test]
    fn the_tool_list_and_search_have_an_hourly_limit_in_every_tier() {
        for (tier, limit) in [
            (ZaruTier::Free, 60),
            (ZaruTier::Pro, 300),
            (ZaruTier::Business, 1_000),
            (ZaruTier::Enterprise, 5_000),
        ] {
            let policies = tier_defaults(&tier);
            for tool in ["aegis.tools.list", "aegis.tools.search"] {
                let policy = policies
                    .iter()
                    .find(|p| {
                        p.resource_type
                            == RateLimitResourceType::SealToolCall {
                                tool_pattern: tool.into(),
                            }
                    })
                    .unwrap_or_else(|| panic!("{tier:?} has no policy for {tool}"));
                assert_eq!(
                    policy
                        .windows
                        .get(&RateLimitBucket::Hourly)
                        .map(|window| window.limit),
                    Some(limit),
                    "{tier:?} {tool}"
                );
            }
        }
    }

    #[test]
    fn enterprise_agent_monthly_limit() {
        let policies = tier_defaults(&ZaruTier::Enterprise);
        let agent = policies
            .iter()
            .find(|p| p.resource_type == RateLimitResourceType::AgentExecution)
            .expect("agent execution policy");
        let monthly = agent
            .windows
            .get(&RateLimitBucket::Monthly)
            .expect("monthly window");
        assert_eq!(monthly.limit, 200_000);
    }

    #[test]
    fn seal_tool_policies_use_single_window() {
        let policies = tier_defaults(&ZaruTier::Pro);
        for p in &policies {
            if let RateLimitResourceType::SealToolCall { tool_pattern } = &p.resource_type {
                assert_eq!(
                    p.windows.len(),
                    1,
                    "tool {tool_pattern} should have exactly one window"
                );
                // Discovery tools use hourly windows; all others use per-minute
                let is_discovery =
                    tool_pattern.contains(".search") || tool_pattern == "aegis.tools.list";
                if is_discovery {
                    assert!(p.windows.contains_key(&RateLimitBucket::Hourly));
                } else {
                    assert!(p.windows.contains_key(&RateLimitBucket::PerMinute));
                }
            }
        }
    }
}
