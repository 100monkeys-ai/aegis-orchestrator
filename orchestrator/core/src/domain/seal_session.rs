// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # SEAL Session Aggregate (BC-12, ADR-035)
//!
//! `BC-12` refers to the bounded context that owns SEAL session lifecycle logic, and
//! `ADR-035` is the architecture decision record that defines the design of this
//! aggregate and its invariants (see the project's architecture decision records).
//!
//! Domain model for the **Signed Envelope Attestation Layer** session lifecycle.
//! Each agent execution that uses MCP tools goes through an attestation handshake
//! (see [`crate::application::attestation_service`]) to receive a [`SealSession`],
//! which then authorises every subsequent tool call.
//!
//! ## Session Lifecycle
//!
//! ```text
//! AttestationRequest (agent sends ephemeral Ed25519 public key + container ID)
//!   └─ AttestationService validates container identity
//!   └─ SealSession::new(agent_id, execution_id, public_key, jwt, security_context)
//!         └─ SealSession::evaluate_call(envelope) ← called on every tool invocation
//!         └─ SealSession::revoke(reason)           ← on execution end or security incident
//! ```
//!
//! ## Invariants
//!
//! - There is at most **one** `Active` session per (`agent_id`, `execution_id`) pair.
//! - A session is valid for 1 hour from creation; [`SealSession::evaluate_call`] rejects
//!   calls after `expires_at`.
//! - The agent's `agent_public_key` (Ed25519) is **ephemeral** — generated per-execution
//!   and never written to persistent storage.
//! - `evaluate_call` is the single enforcement point: it checks status, expiry, signature,
//!   and `SecurityContext` policy in that order.
//!
//! ## Anti-Corruption Layer
//!
//! [`EnvelopeVerifier`] is a domain trait that abstracts over the cryptographic
//! details of SEAL envelope parsing. The infrastructure implementation lives in
//! [`crate::infrastructure::seal::envelope`] and uses `ed25519-dalek` for verification.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::agent::AgentId;
use crate::domain::execution::ExecutionId;
use crate::domain::mcp::PolicyViolation;
use crate::domain::secrets::SensitiveString;
use crate::domain::security_context::SecurityContext;
use crate::domain::tenant::TenantId;

/// Default session time-to-live in hours.
///
/// Operators can adjust this constant to change how long SEAL sessions remain valid
/// after creation, without modifying the rest of the session lifecycle logic.
const SESSION_TTL_HOURS: i64 = 1;

/// Opaque identifier for a single SEAL session (one per agent execution).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub Uuid);

impl SessionId {
    /// Generate a new random session ID.
    ///
    /// This uses a UUID v4 and relies on its statistical uniqueness; the probability of
    /// collision is negligible for realistic volumes of sessions. Any additional collision
    /// handling (for example, enforcing a unique constraint at the persistence layer) is
    /// expected to be performed outside this constructor.
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Lifecycle state of an [`SealSession`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SessionStatus {
    /// The session is valid and can authorise tool calls.
    Active,
    /// The session's `expires_at` timestamp has passed. No new tool calls are permitted.
    Expired,
    /// The session was explicitly revoked by the orchestrator, with a human-readable reason.
    Revoked { reason: String },
}

/// The operator escalation a SEAL session was attested under (AEGIS ADR-129
/// D14): which escalation to re-check at every call (D19) and the role it
/// grants. The session's own `tenant_id` is the holding key's home tenant
/// (the Update's U1).
#[derive(Debug, Clone, PartialEq)]
pub struct SealOperatorEscalation {
    pub escalation_id: uuid::Uuid,
    pub aegis_role: crate::domain::iam::AegisRole,
    /// The workspace the key is kept in, when it is not the home tenant the
    /// session acts in: what the escalation moved the key out of (ADR-129 —
    /// Updates, Y3).
    pub left_workspace: Option<String>,
}

/// Errors that can occur when evaluating an SEAL envelope against a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SealSessionError {
    /// The session is not in `Active` state. Includes the current status for diagnostics.
    SessionInactive(SessionStatus),
    /// The session's TTL has elapsed (checked against `expires_at`).
    SessionExpired,
    /// The tool call was rejected by the agent's [`crate::domain::security_context::SecurityContext`].
    PolicyViolation(PolicyViolation),
    /// The SEAL envelope could not be parsed (missing required fields).
    MalformedPayload(String),
    /// Replay protection rejected the envelope metadata.
    ReplayProtectionFailed(String),
    /// The Ed25519 signature on the envelope did not verify against the session's stored public key.
    SignatureVerificationFailed(String),
    /// A semantic judge agent did not respond within the allotted timeout window.
    JudgeTimeout(String),
    /// An unexpected internal error occurred (e.g. infrastructure or service failure).
    InternalError(String),
    /// Tool call arguments failed required-field validation against the tool's input schema.
    ///
    /// Returned by [`crate::application::tool_invocation_service::ToolInvocationService`] before
    /// dispatch when a known tool is called without all of its required parameters present or
    /// when a parameter value is semantically invalid (e.g. `cmd.run` with an empty `command`).
    /// Maps to MCP JSON-RPC error code `-32602` (Invalid params).
    InvalidArguments(String),
    /// A requested resource (e.g. agent, execution) could not be found.
    NotFound(String),
    /// A required configuration value is missing or invalid.
    ConfigurationError(String),
    /// A tool argument supplied a `tenant_id` that does not match the
    /// authenticated caller's tenant, and the identity is not permitted to
    /// delegate to other tenants. ADR-097, ADR-100.
    TenantMismatch {
        authenticated: String,
        requested: String,
    },
    /// An upstream service used by a built-in tool (e.g. Brave Search,
    /// remote HTTP fetch) returned a transient failure such as HTTP 429
    /// Too Many Requests, 5xx, transport error, or unparseable response.
    ///
    /// This variant exists so that transient external-service failures are
    /// **never** conflated with SEAL signature verification failures. It is
    /// classified as `Recoverable` by the inner-loop error classifier so
    /// the LLM receives the error as a normal tool-call failure and can
    /// adapt (per ADR-005 iterative refinement).
    UpstreamUnavailable(String),
    /// The session was attested under an operator escalation that has since
    /// ended (AEGIS ADR-129 D19): a call arriving after the end is refused.
    /// Displayed as the record's error code, `operator_escalation_expired`.
    OperatorEscalationExpired,
    /// A refusal whose answer to the caller of `POST /v1/seal/invoke` was
    /// decided where it was built (AEGIS ADR-035, Update of 2026-10-04, R5).
    /// `shown` is the error as the inner loop and the operator's log have
    /// always seen it: its text and its class are unchanged. `answer` is what
    /// the route tells the caller, built only from the caller's own inputs.
    Answered {
        answer: CallerAnswer,
        shown: Box<SealSessionError>,
    },
}

/// What the tool invoke route tells its caller for a refusal built as
/// [`SealSessionError::Answered`] (AEGIS ADR-035, Update of 2026-10-04, R4).
/// Each caller-facing message holds only the caller's own business: what they
/// sent, named as they named it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallerAnswer {
    /// The caller's arguments are invalid (422 `INVALID_ARGUMENTS`).
    InvalidArguments(String),
    /// A resource of the caller's was not found (404 `NOT_FOUND`).
    NotFound(String),
    /// The call conflicts with the caller's own state (409 `CONFLICT`).
    Conflict(String),
    /// The caller reached a quota or tier limit of their own (422 `QUOTA_EXCEEDED`).
    QuotaExceeded(String),
    /// The semantic judge rejected the caller's call (403 `JUDGE_REJECTED`).
    JudgeRejected(String),
    /// The caller's filesystem policy does not permit the path they named
    /// (403 `PATH_NOT_ALLOWED`).
    PathNotAllowed(String),
    /// The caller named a resource of another tenant (403 `TENANT_MISMATCH`).
    TenantMismatch(String),
    /// The caller asked `POST /v1/seal/attest` for a security context its
    /// verified identity does not entitle it to (403 `CONTEXT_NOT_ALLOWED`,
    /// AEGIS ADR-035 — Updates, the attest-authority clauses). The message is
    /// fixed: it names no context, so it tells nothing of which exist.
    ContextNotAllowed,
    /// The caller's security context cannot be read on this node, so nothing
    /// runs under it (403 `CONTEXT_CLOSED`). The message names the context,
    /// where it is configured and what could not be read.
    ContextClosed(String),
    /// The operation the caller asked for is not built yet (501 `NOT_IMPLEMENTED`).
    NotImplemented(String),
    /// The caller's own edge did not answer (503 `EDGE_UNAVAILABLE`).
    EdgeUnavailable(String),
    /// An internal failure: the caller is told only its class.
    Internal(InternalFailure),
    /// The tool needs the acting user's own credential and the call carries
    /// none: no binding of that user granted to the acting agent or workflow,
    /// or no person recorded for the run (403 `CREDENTIAL_BINDING_REQUIRED`,
    /// AEGIS ADR-132 H3; ADR-035's rows for it).
    CredentialBindingRequired {
        /// The caller-facing sentence: never a credential.
        message: String,
    },
    /// The remote server refused the user's stored credential (403
    /// `CREDENTIAL_REJECTED`).
    CredentialRejected {
        /// The caller-facing sentence: never a credential.
        message: String,
    },
    /// The remote server refused the call with an error of its own; the
    /// message is its text, any echo of the credential replaced (422
    /// `REMOTE_TOOL_ERROR`).
    RemoteToolError(String),
    /// The tool's response is larger than the capability its call runs under
    /// allows (403 `LIMIT_EXCEEDED`): the gateway's sentence, which names the
    /// limit and holds nothing of the response.
    LimitExceeded(String),
    /// A CLI tool needs the network, and the call's security context lets its
    /// tools reach none (403 `EGRESS_NOT_ALLOWED`): the sentence names the
    /// tool.
    EgressNotAllowed(String),
    /// A CLI tool needs the network, and the SEAL gateway is set up to give
    /// it none (503 `EGRESS_NOT_CONFIGURED`): the sentence names the tool,
    /// never a setting, which is the log's.
    EgressNotConfigured(String),
    /// A CLI tool runs with a tenant secret, and the call carried none (503
    /// `CREDENTIAL_MISSING`): the sentence names the tool.
    CredentialMissing(String),
    /// A CLI tool's secret was sealed to a key the SEAL gateway no longer
    /// holds (503 `CREDENTIAL_KEY_STALE`): nothing ran, and the call may be
    /// made again. The sentence names the tool.
    CredentialKeyStale(String),
    /// The remote server is limiting requests (429 `RATE_LIMIT_EXCEEDED`,
    /// AEGIS ADR-137 R6): the gateway's sentence, and the seconds the server
    /// asked the caller to wait when it said.
    RemoteRateLimited {
        message: String,
        retry_after_seconds: Option<u64>,
    },
    /// The remote server could not be reached from the platform (503
    /// `SERVICE_UNAVAILABLE`, ADR-137 R5): the gateway's sentence, which
    /// names the server and the reason and never a credential.
    RemoteUnreachable(String),
    /// Search over agents or workflows cannot be asked on this node now (503
    /// `SERVICE_UNAVAILABLE`): the sentence says so and names the list tool to
    /// use meanwhile, never the reason, which is the log's.
    SearchUnavailable(String),
    /// A call that would carry a credential found no confidential channel to
    /// the SEAL gateway (503 `CREDENTIAL_CHANNEL_NOT_CONFIDENTIAL`, an
    /// internal class: the caller reads the fixed sentence, the operator's
    /// log the reason; AEGIS ADR-132 H8).
    CredentialChannelNotConfidential,
    /// The context-tools listing was asked on a session bound to an agent's
    /// execution: the listing serves a conversation only, an agent's run
    /// listing its own tools (403 `EXECUTION_BOUND_SESSION`, AEGIS ADR-132
    /// S8). The message is fixed.
    ExecutionBoundSession,
    /// A tool the chosen profile does not admit (403 `TOOL_NOT_IN_PROFILE`,
    /// AEGIS ADR-140 D7; Zaru ADR-0070 D1 (d)): the sentence alone.
    ToolNotInProfile(String),
    /// The profile chosen for a conversation names no usable connection of
    /// the tool's family, which the person has connected (403
    /// `CONNECTION_NOT_IN_PROFILE`, AEGIS ADR-140 D6): the sentence alone. A
    /// code of its own, so a reader tells it from a run with no profile.
    ConnectionNotInProfile(String),
    /// A tool only an operator may call, called by a caller who is not one
    /// (403 `OPERATOR_ONLY`, AEGIS security-audits/014 §5, fix B): the
    /// sentence names the tool.
    OperatorOnly(String),
    /// A tool that would go past the network the caller's run is narrowed to
    /// (403 `RUN_NETWORK_NARROWED`, AEGIS ADR-169, Update of 2026-12-23):
    /// the sentence names the tool and the limit.
    RunNetworkNarrowed(String),
    /// A direct change to an agent or a workflow made from a Zaru chat
    /// turn, a call attested by the person's own session token (403
    /// `GENERATE_ONLY_IN_CHAT`, AEGIS ADR-148, Update of 2026-12-16): in a
    /// chat, agents and workflows are built by generation. The sentence
    /// names the generation tools.
    GenerateOnlyInChat(String),
    /// A tool whose scope the API key that attested the session does not
    /// hold (403 `KEY_SCOPE_MISSING`, AEGIS DEC-93 clause 7): the sentence
    /// names the tool and the scope.
    KeyScopeMissing(String),
    /// The session acts in a team that is now a suspended colony (402
    /// `COLONY_SUSPENDED`, ADR-111). The message is fixed.
    ColonySuspended,
    /// The session's person is not an active member of the team the session
    /// acts in (403 `NOT_A_TEAM_MEMBER`, ADR-111). The message is fixed.
    NotATeamMember,
    /// The session's tenant is suspended by an operator (403
    /// `TENANT_SUSPENDED`, ADR-073 §6). The message is fixed.
    TenantSuspended,
    /// The session's tenant is deleted (403 `TENANT_DELETED`). The message is
    /// fixed.
    TenantDeleted,
    /// `answer`, with what the person lacks and where it is resolved
    /// (`error.needs`, Zaru ADR-0070 D1): the refusal keeps `answer`'s
    /// status, code and message.
    Needs {
        answer: Box<CallerAnswer>,
        needs: RefusalNeeds,
    },
}

/// The class of an internal failure, which alone reaches the caller
/// (AEGIS ADR-035, Update of 2026-10-04, R3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InternalFailure {
    /// 500 `INTERNAL_ERROR`: a database, repository or platform-state failure.
    Server,
    /// 503 `UPSTREAM_UNAVAILABLE`: a service the tool depends on did not
    /// answer. 503, not 502, because the edge in front of the route replaces
    /// an origin 502's body with its own page; the route adds `Retry-After`
    /// (AEGIS ADR-035, Update of 2026-10-08 (U1)).
    Upstream,
    /// 503 `SERVICE_UNAVAILABLE`: the tool is not configured or not available on this node.
    Unavailable,
}

/// What a person or an MCP client reads of a tool call a limit refused. The
/// tool is named where the violation holds its name, and the limit where it
/// holds one: a limit that could not be read is a violation with neither.
fn tool_limit_sentence(tool: &str, bucket: &str, limit: u64, retry_after_seconds: u64) -> String {
    use crate::domain::rate_limit::{limit_sentence, LimitHolder, RateLimitBucket};
    let named = tool.contains('.') && !tool.contains(|c: char| c.is_whitespace() || c == '{');
    let what = if named {
        format!("calls of {tool}")
    } else {
        "tool calls".to_string()
    };
    let window = match bucket {
        "per_minute" => Some(RateLimitBucket::PerMinute),
        "hourly" => Some(RateLimitBucket::Hourly),
        "daily" => Some(RateLimitBucket::Daily),
        "weekly" => Some(RateLimitBucket::Weekly),
        "monthly" => Some(RateLimitBucket::Monthly),
        _ => None,
    };
    limit_sentence(
        LimitHolder::Person,
        &what,
        window.filter(|_| limit > 0),
        limit,
        retry_after_seconds,
    )
}

/// The rate limit a 429 answer carries in its headers (AEGIS ADR-072 §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitHint {
    pub limit: u64,
    pub remaining: u64,
    pub retry_after_seconds: u64,
}

/// The answer of `POST /v1/seal/invoke` to one refusal (AEGIS ADR-035,
/// Update of 2026-10-04, R1 to R4): the status, the stable machine code,
/// ADR-035's `status` member and the message. An internal failure's message
/// is the fixed sentence of its class; its detail goes only to the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealRefusal {
    /// HTTP status code.
    pub http_status: u16,
    /// `error.code`: the stable machine code.
    pub code: &'static str,
    /// The body's `status` member: `policy_violation` or `error`.
    pub status: &'static str,
    /// `error.message`.
    pub message: String,
    /// True when the refusal is an internal failure (5xx, detail logged at error level).
    pub internal: bool,
    /// The rate limit, on a 429.
    pub rate_limit: Option<RateLimitHint>,
    /// `error.needs`: what the person lacks and the page that resolves it,
    /// on a refusal for a missing connection or profile (Zaru ADR-0070 D1).
    pub needs: Option<RefusalNeeds>,
}

/// What a refusal for a missing connection or profile says is missing and
/// where it is resolved (Zaru ADR-0070 D1 (a), AEGIS ADR-035's Update
/// `error-needs-2026-10-15`), set where the refusal is raised, never read
/// from its sentence. `family` is `mailbox`, `calendar`, a remote server's
/// own name or `profile`; `page` is a path of Zaru Web.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusalNeeds {
    pub family: String,
    pub page: String,
    /// Beside a profile's refusal of an `aegis.` tool (P1): the tool, the
    /// profile, its preset and whether one click grants it, written flat
    /// into `needs` (`kind: "aegis_access"`). Boxed, so a refusal without
    /// it costs one pointer: every tool's `Result` carries the error.
    #[serde(flatten, default, skip_serializing_if = "Option::is_none")]
    pub aegis_access: Option<Box<crate::domain::aegis_presets::AegisAccess>>,
}

/// The Zaru Web page where every connection family is connected (Zaru
/// ADR-0070 D1 (c)).
pub const CONNECTIONS_PAGE: &str = "/vault/connections";
/// The Zaru Web page listing the person's profiles (Zaru ADR-0070 D1 (c)).
pub const PROFILES_PAGE: &str = "/vault/profiles";
/// The `family` of a refusal a profile resolves.
pub const PROFILE_FAMILY: &str = "profile";

impl RefusalNeeds {
    /// A connection of `family` (`mailbox`, `calendar` or a server's name),
    /// connected on the Connections page.
    pub fn connection(family: &str) -> Self {
        Self {
            family: family.to_string(),
            page: CONNECTIONS_PAGE.to_string(),
            aegis_access: None,
        }
    }

    /// The profile `id`, on its own page; a profile that no longer exists
    /// (`None`), on the Profiles page.
    pub fn profile(id: Option<Uuid>) -> Self {
        Self {
            family: PROFILE_FAMILY.to_string(),
            page: match id {
                Some(id) => format!("{PROFILES_PAGE}/{id}"),
                None => PROFILES_PAGE.to_string(),
            },
            aegis_access: None,
        }
    }

    /// These needs with `access` beside them (P1).
    pub fn with_aegis_access(self, access: Box<crate::domain::aegis_presets::AegisAccess>) -> Self {
        Self {
            aegis_access: Some(access),
            ..self
        }
    }
}

/// The fixed message of an attestation refused for a context the caller's
/// identity is not entitled to.
pub const CONTEXT_NOT_ALLOWED_MESSAGE: &str =
    "The security context this attestation asked for is not one your identity may attest.";
/// The fixed message of a context-tools listing asked on a session bound to
/// an agent's execution (AEGIS ADR-132 S8).
pub const EXECUTION_BOUND_SESSION_MESSAGE: &str =
    "This listing is for a conversation, not an agent's run.";
/// The fixed message of an internal failure of each class (R3).
pub const INTERNAL_ERROR_MESSAGE: &str =
    "The request could not be completed because of an internal error.";
/// The fixed message of an upstream failure (R3).
pub const UPSTREAM_UNAVAILABLE_MESSAGE: &str =
    "A service this tool depends on did not answer. Try again in a moment.";
/// The fixed message of a tool not available on this node (R3).
pub const SERVICE_UNAVAILABLE_MESSAGE: &str = "This tool is not available right now.";
/// The message of every 402 `COLONY_SUSPENDED` (ADR-111).
pub const COLONY_SUSPENDED_MESSAGE: &str =
    "This team's workspace is suspended. The team's owner must restore a Business or Enterprise subscription.";
/// The message of every 403 `NOT_A_TEAM_MEMBER` (ADR-111): the tenant
/// middleware's sentence for the same refusal.
pub const NOT_A_TEAM_MEMBER_MESSAGE: &str = "You are not an active member of this team.";

impl SealRefusal {
    fn caller(http_status: u16, code: &'static str, message: String) -> Self {
        Self {
            http_status,
            code,
            status: "error",
            message,
            internal: false,
            rate_limit: None,
            needs: None,
        }
    }

    fn policy(http_status: u16, code: &'static str, message: String) -> Self {
        Self {
            status: "policy_violation",
            ..Self::caller(http_status, code, message)
        }
    }

    fn internal(class: InternalFailure) -> Self {
        let (http_status, code, message) = match class {
            InternalFailure::Server => (500, "INTERNAL_ERROR", INTERNAL_ERROR_MESSAGE),
            InternalFailure::Upstream => {
                (503, "UPSTREAM_UNAVAILABLE", UPSTREAM_UNAVAILABLE_MESSAGE)
            }
            InternalFailure::Unavailable => {
                (503, "SERVICE_UNAVAILABLE", SERVICE_UNAVAILABLE_MESSAGE)
            }
        };
        Self {
            http_status,
            code,
            status: "error",
            message: message.to_string(),
            internal: true,
            rate_limit: None,
            needs: None,
        }
    }
}

impl InternalFailure {
    /// What an agent's run is told of a fault of the platform's own (DEC-35):
    /// what the call may have done, and the id the operator's log has the
    /// fault's text under.
    pub fn sentence_for_a_run(self, request_id: Uuid) -> String {
        let said = match self {
            Self::Server => {
                "The platform could not complete this call because of an internal error. \
                 The call may have taken effect in part."
            }
            Self::Upstream => {
                "A service this tool depends on failed or did not answer. \
                 The call may have taken effect in part."
            }
            Self::Unavailable => {
                "This tool is not available right now. \
                 Nothing was done, so the call may be tried again."
            }
        };
        format!("{said} (request id {request_id})")
    }
}

impl CallerAnswer {
    /// The class of an internal answer; `None` for one that tells the caller
    /// their own business.
    fn internal_class(&self) -> Option<InternalFailure> {
        match self {
            Self::Internal(class) => Some(*class),
            Self::CredentialChannelNotConfidential => Some(InternalFailure::Unavailable),
            Self::Needs { answer, .. } => answer.internal_class(),
            _ => None,
        }
    }
}

impl SealSessionError {
    /// The class of a fault of the platform's own, whose text an agent's run
    /// is not shown (DEC-35). `None` for an error whose text is the agent's to
    /// read: it was built for them, or they can act on it.
    pub fn platform_fault(&self) -> Option<InternalFailure> {
        match self {
            Self::InternalError(_) => Some(InternalFailure::Server),
            Self::Answered { answer, shown } => shown.platform_fault().and(answer.internal_class()),
            Self::SessionInactive(_)
            | Self::SessionExpired
            | Self::PolicyViolation(_)
            | Self::MalformedPayload(_)
            | Self::ReplayProtectionFailed(_)
            | Self::SignatureVerificationFailed(_)
            | Self::JudgeTimeout(_)
            | Self::InvalidArguments(_)
            | Self::NotFound(_)
            | Self::ConfigurationError(_)
            | Self::TenantMismatch { .. }
            | Self::UpstreamUnavailable(_)
            | Self::OperatorEscalationExpired => None,
        }
    }

    /// Attach the answer the tool invoke route gives the caller, decided
    /// where the error is built (R5). What the log sees is unchanged; the
    /// inner loop reads [`Self::platform_fault`].
    pub fn answered(self, answer: CallerAnswer) -> Self {
        Self::Answered {
            answer,
            shown: Box::new(self),
        }
    }

    /// This refusal with `note` after its own sentence, when it says that a
    /// thing was not found or is another tenant's; any other is unchanged.
    /// Its status, code and `needs` stay, and so does what the log sees.
    pub fn noting_workspace(self, note: &str) -> Self {
        let refusal = self.refusal();
        let message = format!("{}. {note}", refusal.message.trim_end_matches('.'));
        let answer = match refusal.code {
            "NOT_FOUND" => CallerAnswer::NotFound(message),
            "TENANT_MISMATCH" => CallerAnswer::TenantMismatch(message),
            _ => return self,
        };
        self.answered(match refusal.needs {
            Some(needs) => answer.needing(needs),
            None => answer,
        })
    }

    /// The refusal of a call whose security context could not be looked up. A
    /// closed context is answered with its reason; of any other failure the
    /// caller is told only the class.
    pub fn context_unread(error: anyhow::Error) -> Self {
        let shown = Self::ConfigurationError(error.to_string());
        match error.downcast_ref::<crate::domain::node_config::ClosedContext>() {
            Some(closed) => shown.answered(CallerAnswer::ContextClosed(closed.to_string())),
            None => shown,
        }
    }

    /// The answer of `POST /v1/seal/invoke` to this refusal (AEGIS ADR-035,
    /// Update of 2026-10-04, R4). One exhaustive match: a new variant does
    /// not compile until it is classified. Never reads an error's text to
    /// classify it.
    pub fn refusal(&self) -> SealRefusal {
        match self {
            Self::SessionInactive(_) => SealRefusal::caller(
                401,
                "SESSION_INACTIVE",
                "Your session is no longer active. Attest again to start a new one.".to_string(),
            ),
            Self::SessionExpired => SealRefusal::caller(
                401,
                "SESSION_EXPIRED",
                "Your session has expired. Attest again to start a new one.".to_string(),
            ),
            Self::OperatorEscalationExpired => SealRefusal::caller(
                401,
                "OPERATOR_ESCALATION_EXPIRED",
                "Your operator escalation has ended.".to_string(),
            ),
            Self::SignatureVerificationFailed(_) => SealRefusal::caller(
                401,
                "SIGNATURE_INVALID",
                "The request's signature or security token did not verify. Attest again to start a new session."
                    .to_string(),
            ),
            Self::ReplayProtectionFailed(_) => {
                SealRefusal::caller(401, "ENVELOPE_REPLAYED", self.to_string())
            }
            Self::MalformedPayload(_) => {
                SealRefusal::caller(400, "MALFORMED_ENVELOPE", self.to_string())
            }
            Self::PolicyViolation(violation) => {
                let code = match violation {
                    PolicyViolation::ToolNotAllowed { .. } => "TOOL_NOT_ALLOWED",
                    PolicyViolation::ToolExplicitlyDenied { .. } => "TOOL_DENIED",
                    PolicyViolation::RateLimitExceeded {
                        resource_type,
                        bucket,
                        limit,
                        current,
                        retry_after_seconds,
                    } => {
                        let sentence = tool_limit_sentence(
                            resource_type,
                            bucket,
                            *limit,
                            *retry_after_seconds,
                        );
                        let mut refusal = SealRefusal::policy(429, "RATE_LIMIT_EXCEEDED", sentence);
                        refusal.rate_limit = Some(RateLimitHint {
                            limit: *limit,
                            remaining: limit.saturating_sub(*current),
                            retry_after_seconds: *retry_after_seconds,
                        });
                        return refusal;
                    }
                    PolicyViolation::PathOutsideBoundary { .. } => "PATH_NOT_ALLOWED",
                    PolicyViolation::PathTraversalAttempt { .. } => "PATH_TRAVERSAL",
                    PolicyViolation::DomainNotAllowed { .. } => "DOMAIN_NOT_ALLOWED",
                    PolicyViolation::MissingRequiredArgument(_) => "POLICY_ARGUMENT_REQUIRED",
                    PolicyViolation::CommandNotAllowed { .. } => "COMMAND_NOT_ALLOWED",
                    PolicyViolation::SubcommandNotAllowed { .. } => "SUBCOMMAND_NOT_ALLOWED",
                    PolicyViolation::TimeoutExceeded { .. }
                    | PolicyViolation::ConcurrentExecLimitExceeded { .. }
                    | PolicyViolation::OutputSizeLimitExceeded { .. }
                    | PolicyViolation::ExecTimeoutCeilingExceeded { .. } => "LIMIT_EXCEEDED",
                };
                SealRefusal::policy(403, code, self.to_string())
            }
            Self::InvalidArguments(_) => {
                SealRefusal::caller(422, "INVALID_ARGUMENTS", self.to_string())
            }
            Self::NotFound(_) => SealRefusal::caller(404, "NOT_FOUND", self.to_string()),
            Self::TenantMismatch { .. } => {
                SealRefusal::caller(403, "TENANT_MISMATCH", self.to_string())
            }
            Self::InternalError(_) | Self::JudgeTimeout(_) => {
                SealRefusal::internal(InternalFailure::Server)
            }
            Self::ConfigurationError(_) => SealRefusal::internal(InternalFailure::Unavailable),
            Self::UpstreamUnavailable(_) => SealRefusal::internal(InternalFailure::Upstream),
            Self::Answered { answer, .. } => answer.refusal(),
        }
    }
}

impl CallerAnswer {
    /// This answer carrying `needs`.
    pub fn needing(self, needs: RefusalNeeds) -> Self {
        Self::Needs {
            answer: Box::new(self),
            needs,
        }
    }

    /// What the tool invoke route answers for this (AEGIS ADR-035, Update of
    /// 2026-10-04, R5). One exhaustive match.
    pub fn refusal(&self) -> SealRefusal {
        match self {
            Self::InvalidArguments(m) => SealRefusal::caller(422, "INVALID_ARGUMENTS", m.clone()),
            Self::NotFound(m) => SealRefusal::caller(404, "NOT_FOUND", m.clone()),
            Self::Conflict(m) => SealRefusal::caller(409, "CONFLICT", m.clone()),
            Self::QuotaExceeded(m) => SealRefusal::caller(422, "QUOTA_EXCEEDED", m.clone()),
            Self::JudgeRejected(m) => SealRefusal::policy(403, "JUDGE_REJECTED", m.clone()),
            Self::PathNotAllowed(m) => SealRefusal::policy(403, "PATH_NOT_ALLOWED", m.clone()),
            Self::TenantMismatch(m) => SealRefusal::caller(403, "TENANT_MISMATCH", m.clone()),
            Self::ContextNotAllowed => SealRefusal::policy(
                403,
                "CONTEXT_NOT_ALLOWED",
                CONTEXT_NOT_ALLOWED_MESSAGE.to_string(),
            ),
            Self::ContextClosed(m) => SealRefusal::policy(403, "CONTEXT_CLOSED", m.clone()),
            Self::NotImplemented(m) => SealRefusal::caller(501, "NOT_IMPLEMENTED", m.clone()),
            Self::EdgeUnavailable(m) => SealRefusal::caller(503, "EDGE_UNAVAILABLE", m.clone()),
            Self::Internal(class) => SealRefusal::internal(*class),
            Self::CredentialBindingRequired { message } => {
                SealRefusal::policy(403, "CREDENTIAL_BINDING_REQUIRED", message.clone())
            }
            Self::CredentialRejected { message } => {
                SealRefusal::caller(403, "CREDENTIAL_REJECTED", message.clone())
            }
            Self::RemoteToolError(m) => SealRefusal::caller(422, "REMOTE_TOOL_ERROR", m.clone()),
            Self::LimitExceeded(m) => SealRefusal::policy(403, "LIMIT_EXCEEDED", m.clone()),
            Self::EgressNotAllowed(m) => SealRefusal::policy(403, "EGRESS_NOT_ALLOWED", m.clone()),
            Self::EgressNotConfigured(m) => {
                SealRefusal::caller(503, "EGRESS_NOT_CONFIGURED", m.clone())
            }
            Self::CredentialMissing(m) => SealRefusal::caller(503, "CREDENTIAL_MISSING", m.clone()),
            Self::CredentialKeyStale(m) => {
                SealRefusal::caller(503, "CREDENTIAL_KEY_STALE", m.clone())
            }
            Self::RemoteRateLimited { message, .. } => {
                SealRefusal::caller(429, "RATE_LIMIT_EXCEEDED", message.clone())
            }
            Self::RemoteUnreachable(m) | Self::SearchUnavailable(m) => {
                SealRefusal::caller(503, "SERVICE_UNAVAILABLE", m.clone())
            }
            Self::CredentialChannelNotConfidential => SealRefusal {
                code: "CREDENTIAL_CHANNEL_NOT_CONFIDENTIAL",
                ..SealRefusal::internal(InternalFailure::Unavailable)
            },
            Self::ExecutionBoundSession => SealRefusal::policy(
                403,
                "EXECUTION_BOUND_SESSION",
                EXECUTION_BOUND_SESSION_MESSAGE.to_string(),
            ),
            Self::ToolNotInProfile(m) => SealRefusal::policy(403, "TOOL_NOT_IN_PROFILE", m.clone()),
            Self::ConnectionNotInProfile(m) => {
                SealRefusal::policy(403, "CONNECTION_NOT_IN_PROFILE", m.clone())
            }
            Self::OperatorOnly(m) => SealRefusal::policy(403, "OPERATOR_ONLY", m.clone()),
            Self::RunNetworkNarrowed(m) => {
                SealRefusal::policy(403, "RUN_NETWORK_NARROWED", m.clone())
            }
            Self::GenerateOnlyInChat(m) => {
                SealRefusal::policy(403, "GENERATE_ONLY_IN_CHAT", m.clone())
            }
            Self::KeyScopeMissing(m) => SealRefusal::policy(403, "KEY_SCOPE_MISSING", m.clone()),
            Self::TenantSuspended => SealRefusal::caller(
                403,
                "TENANT_SUSPENDED",
                crate::domain::tenancy::TENANT_SUSPENDED_MESSAGE.to_string(),
            ),
            Self::TenantDeleted => SealRefusal::caller(
                403,
                "TENANT_DELETED",
                crate::domain::tenancy::TENANT_DELETED_MESSAGE.to_string(),
            ),
            Self::ColonySuspended => SealRefusal::caller(
                402,
                "COLONY_SUSPENDED",
                COLONY_SUSPENDED_MESSAGE.to_string(),
            ),
            Self::NotATeamMember => SealRefusal::caller(
                403,
                "NOT_A_TEAM_MEMBER",
                NOT_A_TEAM_MEMBER_MESSAGE.to_string(),
            ),
            Self::Needs { answer, needs } => SealRefusal {
                needs: Some(needs.clone()),
                ..answer.refusal()
            },
        }
    }
}

impl std::fmt::Display for SealSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionInactive(status) => write!(f, "Session is inactive: {status:?}"),
            Self::SessionExpired => write!(f, "Session has expired"),
            Self::PolicyViolation(v) => write!(f, "Policy violation: {v}"),
            Self::MalformedPayload(msg) => write!(f, "Malformed MCP payload: {msg}"),
            Self::ReplayProtectionFailed(msg) => write!(f, "Replay protection failed: {msg}"),
            Self::SignatureVerificationFailed(e) => {
                write!(f, "Signature verification failed: {e}")
            }
            Self::JudgeTimeout(msg) => write!(f, "Judge timed out: {msg}"),
            Self::InternalError(msg) => write!(f, "Internal error: {msg}"),
            Self::InvalidArguments(msg) => write!(f, "Invalid tool arguments: {msg}"),
            Self::NotFound(msg) => write!(f, "Not found: {msg}"),
            Self::ConfigurationError(msg) => write!(f, "Configuration error: {msg}"),
            Self::TenantMismatch {
                authenticated,
                requested,
            } => write!(
                f,
                "Tenant mismatch: caller is authenticated as tenant '{authenticated}' but requested operation on tenant '{requested}'"
            ),
            Self::UpstreamUnavailable(msg) => {
                write!(f, "Upstream service unavailable: {msg}")
            }
            Self::OperatorEscalationExpired => write!(f, "operator_escalation_expired"),
            Self::Answered { shown, .. } => shown.fmt(f),
        }
    }
}

impl std::error::Error for SealSessionError {}

/// Domain-level abstraction over SEAL envelope cryptography.
///
/// This trait keeps the domain layer free of `ed25519-dalek` and JSON-Web-Token
/// dependencies. The infrastructure implementation ([`crate::infrastructure::seal::envelope`])
/// provides the concrete verification logic.
///
/// # Security
///
/// Implementations **must** perform constant-time signature verification. Timing
/// side-channels on `verify_signature` can leak private key material.
pub trait EnvelopeVerifier {
    /// Return the SEAL security token carried by the envelope. It prints
    /// redacted; read it with `expose()` only where it is compared or signed.
    fn security_token(&self) -> &SensitiveString;

    /// Verify that the envelope's Ed25519 signature was produced by the holder of `public_key_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`SealSessionError::SignatureVerificationFailed`] if the signature is invalid
    /// or `public_key_bytes` is not a valid Ed25519 public key.
    fn verify_signature(&self, public_key_bytes: &[u8]) -> Result<(), SealSessionError>;

    /// Extract the MCP tool name from the inner MCP payload of the envelope.
    ///
    /// Returns `None` if the payload is missing or the `method` field is absent.
    fn extract_tool_name(&self) -> Option<String>;

    /// Extract the MCP tool arguments from the inner MCP payload.
    ///
    /// Returns `None` if the payload is missing or the `params` field is absent.
    fn extract_arguments(&self) -> Option<serde_json::Value>;

    /// Return a stable per-envelope nonce identifier used for replay detection.
    ///
    /// Audit 002 §4.17 requires that recently-seen envelopes be rejected
    /// inside the 30 s freshness window. The returned string MUST be unique
    /// per envelope (the signature bytes are a natural choice — they bind
    /// payload + timestamp + security_token via Ed25519 over the canonical
    /// message). Callers consult a nonce store keyed by this value.
    fn replay_nonce(&self) -> String;
}

/// The credential that attested a session (Zaru ADR-0071 D1 (c)): the
/// person's own session token, as Zaru Web's turn presents it, or an API key
/// with the profile chosen for it, if any (D3). A call is the person's own
/// chat turn only when its session is `Interactive` and its execution has no
/// record; every execution is a run, whatever attested its starter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum AttestingCredential {
    /// The person's own session token (Zaru Web's turn).
    Interactive,
    /// An API key, carrying the profile chosen for it on the API keys page,
    /// or none.
    ApiKey { profile: Option<Uuid> },
    /// The orchestrator itself, which issued the session to the run's
    /// container when it started it (ADR-088 §A8): the container's
    /// `AEGIS_SEAL_TOKEN` and `AEGIS_SEAL_PRIVATE_KEY`.
    Issued,
    /// A machine token a workload identity's exchange issued (AEGIS ADR-164
    /// W6), carrying its binding and the binding's profile, which bounds
    /// every call of the session as an API key's profile does.
    Workload { profile: Uuid, binding: Uuid },
}

/// The SEAL envelope that started a run, kept on the run's start record
/// (AEGIS ADR-167 D1; ADR-164 W6): which attested session's envelope it was,
/// and which envelope. A run started over `/v1/seal/invoke` (or a sealed
/// route) records it; a run started any other way records none.
///
/// - `session_id`: the attested session's id, which is its security token's
///   `jti`: the value `/v1/seal/attest` answered as `session_id`, and the one
///   a workload's `identity.session_attested` audit row names beside the
///   machine token's own `jti`.
/// - `envelope_digest`: the lowercase hex SHA-256 of the envelope's Ed25519
///   signature as sent (base64). The signature covers the security token,
///   the payload and the timestamp, so the digest names exactly this
///   envelope, and it is the value the replay guard holds for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealStartAttestation {
    pub session_id: String,
    pub envelope_digest: String,
}

impl SealStartAttestation {
    /// The attestation of the envelope carrying `security_token` and
    /// `signature`, read after the envelope was verified. `None` when the
    /// token carries no `jti`, which no attested session's token lacks.
    pub fn of_envelope(security_token: &str, signature: &str) -> Option<Self> {
        use base64::Engine;
        use sha2::{Digest, Sha256};
        let claims = security_token.split('.').nth(1)?;
        let claims: serde_json::Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(claims.trim_end_matches('='))
                .ok()?,
        )
        .ok()?;
        let session_id = claims.get("jti")?.as_str()?.to_string();
        Some(Self {
            session_id,
            envelope_digest: hex::encode(Sha256::digest(signature.as_bytes())),
        })
    }
}

/// Aggregate root for the SEAL session lifecycle (BC-12, ADR-035).
///
/// Represents the security contract between one agent execution and the orchestrator.
/// Created during attestation; authorises every MCP tool call via [`SealSession::evaluate_call`].
///
/// # Invariants
///
/// - `status` starts as `Active` and transitions monotonically to `Expired` or `Revoked`.
/// - `agent_public_key` is the ephemeral Ed25519 public key generated per-execution.
/// - `expires_at` is set to 1 hour from `created_at` at construction time.
/// - Only one `Active` session exists per `(agent_id, execution_id)` pair — enforced
///   by [`crate::domain::seal_session_repository::SealSessionRepository`].
#[derive(Debug, Clone)]
pub struct SealSession {
    /// Session ID (UUID)
    pub id: SessionId,

    /// Agent ID
    pub agent_id: AgentId,

    /// Execution ID
    pub execution_id: ExecutionId,

    /// Agent's public key bytes (for signature verification)
    pub agent_public_key: Vec<u8>,

    /// Issued SecurityToken (a bearer JWT). Prints redacted.
    pub security_token_raw: SensitiveString,

    /// Assigned SecurityContext
    pub security_context: SecurityContext,

    /// Optional upstream principal subject for audit correlation.
    pub principal_subject: Option<String>,

    /// Optional upstream user identifier for consumer-facing sessions.
    pub user_id: Option<String>,

    /// The identity kind of the authenticated caller that attested the
    /// session (AEGIS security-audits/014 §5, B's caveat): set at attestation
    /// from the verified identity, never from a request body. `None` for a
    /// session attested before it was recorded, which rebuilds as it always
    /// did.
    pub caller_identity_kind: Option<crate::domain::iam::IdentityKind>,

    /// Optional workload identifier associated with this session.
    pub workload_id: Option<String>,

    /// Optional Zaru subscription tier bound at attestation time.
    pub zaru_tier: Option<String>,

    /// Tenant that owns this session, extracted from the JWT claims at attestation time.
    pub tenant_id: TenantId,

    /// The operator escalation this session was attested under, when its API
    /// key held one (AEGIS ADR-129 D14). Every call on the session re-checks
    /// that the escalation is still active (D19).
    pub operator_escalation: Option<SealOperatorEscalation>,

    /// The credential that attested the session (Zaru ADR-0071 D1 (c)). A
    /// session no attestation recorded one for is an API key with no
    /// profile, which reaches no connection.
    pub attested_by: AttestingCredential,

    /// The client the person signed in with, when their own session token
    /// attested the session: the verified token's `azp`, never a request
    /// body's. `None` for every other credential, for a token that names no
    /// client and for a session attested before it was recorded.
    pub sign_in_client: Option<String>,

    /// The scopes of the API key that attested the session (AEGIS DEC-93
    /// clause 7), which every call on it is held to; empty for a key that
    /// holds none. `None` for a session no API key attested.
    pub key_scopes: Option<Vec<String>>,

    /// The workload behind the session when a machine token attested it
    /// (AEGIS ADR-164 W6): its binding, re-read at this revision on every
    /// call, and the source claims its gated calls show their approvers.
    pub workload: Option<crate::domain::workload_identity_exchange::WorkloadInitiator>,

    /// Session status
    pub status: SessionStatus,

    /// Timestamps
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl SealSession {
    /// Initialise a new session immediately following successful attestation.
    ///
    /// Sets `status` to `Active` and `expires_at` to 1 hour from now.
    pub fn new(
        agent_id: AgentId,
        execution_id: ExecutionId,
        agent_public_key: Vec<u8>,
        security_token_raw: impl Into<SensitiveString>,
        security_context: SecurityContext,
        tenant_id: TenantId,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: SessionId::new(),
            agent_id,
            execution_id,
            agent_public_key,
            security_token_raw: security_token_raw.into(),
            security_context,
            principal_subject: None,
            user_id: None,
            caller_identity_kind: None,
            workload_id: None,
            zaru_tier: None,
            tenant_id,
            operator_escalation: None,
            attested_by: AttestingCredential::ApiKey { profile: None },
            sign_in_client: None,
            key_scopes: None,
            workload: None,
            status: SessionStatus::Active,
            created_at: now,
            expires_at: now + chrono::Duration::hours(SESSION_TTL_HOURS),
        }
    }

    /// Bind the session to the operator escalation its API key held at
    /// attestation (AEGIS ADR-129 D14).
    pub fn with_operator_escalation(mut self, escalation: SealOperatorEscalation) -> Self {
        self.operator_escalation = Some(escalation);
        self
    }

    /// Record the credential that attested the session (Zaru ADR-0071 D1
    /// (c)).
    pub fn with_attesting_credential(mut self, credential: AttestingCredential) -> Self {
        self.attested_by = credential;
        self
    }

    /// Record the client the person signed in with, or that none is known.
    pub fn with_sign_in_client(mut self, client: Option<String>) -> Self {
        self.sign_in_client = client;
        self
    }

    /// Record the scopes of the API key that attested the session (AEGIS
    /// DEC-93 clause 7).
    pub fn with_key_scopes(mut self, scopes: Option<Vec<String>>) -> Self {
        self.key_scopes = scopes;
        self
    }

    /// Record the workload a machine token attested the session for (AEGIS
    /// ADR-164 W6).
    pub fn with_workload(
        mut self,
        workload: crate::domain::workload_identity_exchange::WorkloadInitiator,
    ) -> Self {
        self.workload = Some(workload);
        self
    }

    /// End the session no later than `not_after` (AEGIS ADR-164 W6: a
    /// machine token's session ends at the token's `exp`).
    pub fn ending_by(mut self, not_after: DateTime<Utc>) -> Self {
        self.expires_at = self.expires_at.min(not_after);
        self
    }

    /// Record the identity kind of the authenticated caller that attested the
    /// session (AEGIS security-audits/014 §5, B's caveat).
    pub fn with_caller_identity_kind(
        mut self,
        kind: Option<crate::domain::iam::IdentityKind>,
    ) -> Self {
        self.caller_identity_kind = kind;
        self
    }

    /// True when the session acts in a team tenant its person switched to
    /// (ADR-111): a consumer's session, or a tenant user's outside their own
    /// realm's tenant, in a `t-` tenant. Such a session's team access is
    /// read again at each call.
    pub fn acts_in_switched_team(&self) -> bool {
        use crate::domain::iam::IdentityKind;
        if !self.tenant_id.is_team()
            || self.operator_escalation.is_some()
            || self.workload.is_some()
        {
            return false;
        }
        match &self.caller_identity_kind {
            Some(IdentityKind::ConsumerUser { .. }) => true,
            Some(IdentityKind::TenantUser { tenant_slug }) => {
                tenant_slug.as_str() != self.tenant_id.as_str()
            }
            _ => false,
        }
    }

    /// True when the session acts in a team tenant with no person's switch
    /// into it (ADR-111): a user of the team's own realm, a service account
    /// or a workload, in a `t-` tenant. Such a session has no membership to
    /// read; the colony's status is read again at each call.
    ///
    /// An operator's session, and one bound to an operator escalation, are
    /// not read: operators are who puts a suspended team right.
    pub fn acts_in_team_with_no_switch(&self) -> bool {
        use crate::domain::iam::IdentityKind;
        if !self.tenant_id.is_team() || self.operator_escalation.is_some() {
            return false;
        }
        if self.workload.is_some() {
            return true;
        }
        match &self.caller_identity_kind {
            Some(IdentityKind::TenantUser { tenant_slug }) => {
                tenant_slug.as_str() == self.tenant_id.as_str()
            }
            Some(IdentityKind::ServiceAccount { .. } | IdentityKind::Workload { .. }) => true,
            _ => false,
        }
    }

    /// Attach optional upstream identity metadata captured during attestation.
    pub fn with_principal_metadata(
        mut self,
        principal_subject: Option<String>,
        user_id: Option<String>,
        workload_id: Option<String>,
        zaru_tier: Option<String>,
    ) -> Self {
        self.principal_subject = principal_subject.filter(|value| !value.trim().is_empty());
        self.user_id = user_id.filter(|value| !value.trim().is_empty());
        self.workload_id = workload_id.filter(|value| !value.trim().is_empty());
        self.zaru_tier = zaru_tier.filter(|value| !value.trim().is_empty());
        self
    }

    /// Authorise a single MCP tool call against this session's policy.
    ///
    /// Enforces the following checks **in order** (first failure returns immediately):
    /// 1. Session is `Active`
    /// 2. Current time is before `expires_at`
    /// 3. Envelope signature verifies against `agent_public_key`
    /// 4. Envelope contains a parseable tool name and arguments
    /// 5. `SecurityContext::evaluate` permits the tool call
    ///
    /// # Errors
    ///
    /// - [`SealSessionError::SessionInactive`] — session is `Expired` or `Revoked`
    /// - [`SealSessionError::SessionExpired`] — TTL exceeded
    /// - [`SealSessionError::SignatureVerificationFailed`] — bad Ed25519 signature
    /// - [`SealSessionError::MalformedPayload`] — envelope missing tool name or args
    /// - [`SealSessionError::PolicyViolation`] — `SecurityContext` denied the call
    ///
    /// # Security
    ///
    /// This is the **single enforcement point** for all SEAL policy checks. Every
    /// tool call from any agent must pass through this method before being forwarded
    /// to the MCP server. See ADR-035 §4 (Enforcement Architecture).
    ///
    /// # Concurrency Contract (Audit 002 §4.37.2)
    ///
    /// `evaluate_call` takes `&mut self` and mutates the session's `status` on
    /// the expiry-transition path. Callers MUST hold an exclusive borrow for the
    /// duration of the call — a `SealSession` MUST NOT be shared across tasks
    /// behind a non-exclusive primitive (`Arc<SealSession>`, `Arc<RwLock<_>>`
    /// in read mode, etc.) while it is being evaluated. The canonical access
    /// pattern is the per-call ownership cycle enforced by
    /// [`crate::domain::seal_session_repository::SealSessionRepository`]:
    /// `find_by_id` → mutate via `evaluate_call` → `save`. Each call gets its
    /// own owned session instance, so concurrent evaluations on the same
    /// `(agent_id, execution_id)` pair are serialised by the repository's
    /// optimistic-concurrency contract rather than by an in-memory mutex on
    /// the aggregate. Wrapping in a `tokio::Mutex` would push the boundary
    /// into the wrong layer (the domain) and is not the chosen design.
    pub fn evaluate_call(
        &mut self,
        envelope: &impl EnvelopeVerifier,
    ) -> Result<(), SealSessionError> {
        let now = Utc::now();

        // 1. Check session is active
        if self.status != SessionStatus::Active {
            return Err(SealSessionError::SessionInactive(self.status.clone()));
        }

        // 2. Check not expired
        if now > self.expires_at {
            // Once the session is past its expiry time, transition it to a terminal
            // `Expired` state so that future calls observe a consistent status.
            self.status = SessionStatus::Expired;
            return Err(SealSessionError::SessionExpired);
        }

        // 3. Ensure the presented token matches the token issued for this session.
        // Constant-time: the time taken must not tell a caller how much of a
        // guessed token was right.
        if envelope.security_token() != &self.security_token_raw {
            return Err(SealSessionError::SignatureVerificationFailed(
                "security token does not match the active SEAL session".to_string(),
            ));
        }

        // 4. Verify signature
        envelope.verify_signature(&self.agent_public_key)?;

        // 5. Extract tool name from MCP payload
        let tool_name = envelope
            .extract_tool_name()
            .ok_or(SealSessionError::MalformedPayload(
                "missing tool name".to_string(),
            ))?;

        let args = envelope
            .extract_arguments()
            .ok_or(SealSessionError::MalformedPayload(
                "missing arguments".to_string(),
            ))?;

        // 6. Evaluate against SecurityContext
        self.security_context
            .evaluate(&tool_name, &args)
            .map_err(SealSessionError::PolicyViolation)
    }

    /// Revoke this session, preventing any further tool calls.
    ///
    /// Should be called when the associated execution terminates (normally or abnormally)
    /// or when a security incident requires immediate session termination.
    /// After revocation, `evaluate_call` will return [`SealSessionError::SessionInactive`].
    pub fn revoke(&mut self, reason: String) {
        // Make revocation idempotent: once the session has reached a terminal state
        // (`Expired` or `Revoked`), do not change its status again. This avoids
        // masking logic bugs where revocation is attempted multiple times.
        match self.status {
            SessionStatus::Active => {
                self.status = SessionStatus::Revoked { reason };
            }
            SessionStatus::Revoked { .. } | SessionStatus::Expired => {
                // Already in a terminal state; ignore subsequent revocation attempts.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::security_context::SecurityContextMetadata;

    /// Every tool's `Result` carries [`SealSessionError`], so it stays
    /// within clippy's `result_large_err` threshold (128 bytes): a large
    /// payload of a refusal is boxed.
    #[test]
    fn the_error_stays_small_enough_to_return() {
        assert!(
            std::mem::size_of::<SealSessionError>() <= 128,
            "SealSessionError is {} bytes",
            std::mem::size_of::<SealSessionError>()
        );
    }

    #[test]
    fn seal_session_debug_does_not_print_the_security_token() {
        let session = SealSession::new(
            AgentId::new(),
            ExecutionId::new(),
            vec![1, 2, 3],
            "Mk7-seal-session-token-marker".to_string(),
            SecurityContext {
                name: "ctx".to_string(),
                description: "ctx".to_string(),
                capabilities: vec![],
                deny_list: vec![],
                metadata: SecurityContextMetadata {
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                    version: 1,
                },
            },
            TenantId::consumer(),
        );
        let printed = format!("{session:?}");
        assert!(
            !printed.contains("Mk7-seal-session-token-marker"),
            "SealSession's Debug printed its security token: {printed}"
        );
        assert!(
            printed.contains("SealSession"),
            "Debug lost the type: {printed}"
        );
    }

    /// AEGIS operations/known-defects-7: after zaru.operator.release an
    /// operator-only tool call was answered 400 with the refusal printed in
    /// Rust's Debug form. The refusal names the tool in words, the form
    /// `PolicyViolation`'s own Display gives it.
    #[test]
    fn a_policy_refusal_names_the_tool_in_words() {
        let refusal = SealSessionError::PolicyViolation(PolicyViolation::ToolNotAllowed {
            tool_name: "aegis.system.info".to_string(),
            allowed_tools: vec!["zaru.*".to_string()],
        });
        assert_eq!(
            refusal.to_string(),
            "Policy violation: tool 'aegis.system.info' is not allowed; permitted tools: [zaru.*]"
        );
    }

    /// AEGIS ADR-035, Update of 2026-10-04, R4: every refusal has one status,
    /// one stable code and ADR-035's `status` member; an internal failure's
    /// message is its class's fixed sentence and holds none of its detail.
    #[test]
    fn every_refusal_maps_to_its_status_code_and_message() {
        let policy = |v: PolicyViolation| SealSessionError::PolicyViolation(v);
        let cases: Vec<(SealSessionError, u16, &str, &str)> = vec![
            (
                SealSessionError::SessionInactive(SessionStatus::Revoked {
                    reason: "Mk7-revocation-reason".into(),
                }),
                401,
                "SESSION_INACTIVE",
                "error",
            ),
            (
                SealSessionError::SessionExpired,
                401,
                "SESSION_EXPIRED",
                "error",
            ),
            (
                SealSessionError::OperatorEscalationExpired,
                401,
                "OPERATOR_ESCALATION_EXPIRED",
                "error",
            ),
            (
                SealSessionError::SignatureVerificationFailed("Mk7-library-text".into()),
                401,
                "SIGNATURE_INVALID",
                "error",
            ),
            (
                SealSessionError::ReplayProtectionFailed(
                    "envelope nonce already seen within freshness window".into(),
                ),
                401,
                "ENVELOPE_REPLAYED",
                "error",
            ),
            (
                SealSessionError::MalformedPayload("missing tool name".into()),
                400,
                "MALFORMED_ENVELOPE",
                "error",
            ),
            (
                policy(PolicyViolation::ToolNotAllowed {
                    tool_name: "aegis.system.info".into(),
                    allowed_tools: vec!["zaru.*".into()],
                }),
                403,
                "TOOL_NOT_ALLOWED",
                "policy_violation",
            ),
            (
                policy(PolicyViolation::ToolExplicitlyDenied {
                    tool_name: "cmd.run".into(),
                }),
                403,
                "TOOL_DENIED",
                "policy_violation",
            ),
            (
                policy(PolicyViolation::RateLimitExceeded {
                    resource_type: "tool_call".into(),
                    bucket: "per_minute".into(),
                    limit: 60,
                    current: 61,
                    retry_after_seconds: 12,
                }),
                429,
                "RATE_LIMIT_EXCEEDED",
                "policy_violation",
            ),
            (
                policy(PolicyViolation::PathOutsideBoundary {
                    path: "/etc/passwd".into(),
                    allowed_paths: vec!["/workspace".into()],
                }),
                403,
                "PATH_NOT_ALLOWED",
                "policy_violation",
            ),
            (
                policy(PolicyViolation::PathTraversalAttempt {
                    path: "../x".into(),
                }),
                403,
                "PATH_TRAVERSAL",
                "policy_violation",
            ),
            (
                policy(PolicyViolation::DomainNotAllowed {
                    domain: "evil.example".into(),
                    allowed_domains: vec![],
                }),
                403,
                "DOMAIN_NOT_ALLOWED",
                "policy_violation",
            ),
            (
                policy(PolicyViolation::MissingRequiredArgument("path".into())),
                403,
                "POLICY_ARGUMENT_REQUIRED",
                "policy_violation",
            ),
            (
                policy(PolicyViolation::CommandNotAllowed {
                    command: "rm".into(),
                    allowed_commands: vec![],
                }),
                403,
                "COMMAND_NOT_ALLOWED",
                "policy_violation",
            ),
            (
                policy(PolicyViolation::SubcommandNotAllowed {
                    command: "git".into(),
                    subcommand: "push".into(),
                    allowed_subcommands: vec![],
                }),
                403,
                "SUBCOMMAND_NOT_ALLOWED",
                "policy_violation",
            ),
            (
                policy(PolicyViolation::ConcurrentExecLimitExceeded {
                    limit: 1,
                    active: 2,
                }),
                403,
                "LIMIT_EXCEEDED",
                "policy_violation",
            ),
            (
                SealSessionError::InvalidArguments("required field 'path' is missing".into()),
                422,
                "INVALID_ARGUMENTS",
                "error",
            ),
            (
                SealSessionError::NotFound("approval request 1".into()),
                404,
                "NOT_FOUND",
                "error",
            ),
            (
                SealSessionError::TenantMismatch {
                    authenticated: "u-1".into(),
                    requested: "u-2".into(),
                },
                403,
                "TENANT_MISMATCH",
                "error",
            ),
            (
                SealSessionError::InternalError("Database error: Mk7-db-text".into()),
                500,
                "INTERNAL_ERROR",
                "error",
            ),
            (
                SealSessionError::JudgeTimeout("Mk7-judge-agent".into()),
                500,
                "INTERNAL_ERROR",
                "error",
            ),
            (
                SealSessionError::ConfigurationError("seal_gateway.url is not configured".into()),
                503,
                "SERVICE_UNAVAILABLE",
                "error",
            ),
            (
                SealSessionError::UpstreamUnavailable("Brave API returned 429".into()),
                503,
                "UPSTREAM_UNAVAILABLE",
                "error",
            ),
        ];
        let answered = |a: CallerAnswer| {
            SealSessionError::InternalError("Mk7-shown-detail".into()).answered(a)
        };
        let mut cases = cases;
        cases.extend([
            (
                answered(CallerAnswer::InvalidArguments("bad".into())),
                422,
                "INVALID_ARGUMENTS",
                "error",
            ),
            (
                answered(CallerAnswer::NotFound("x".into())),
                404,
                "NOT_FOUND",
                "error",
            ),
            (
                answered(CallerAnswer::Conflict("x".into())),
                409,
                "CONFLICT",
                "error",
            ),
            (
                answered(CallerAnswer::QuotaExceeded("x".into())),
                422,
                "QUOTA_EXCEEDED",
                "error",
            ),
            (
                answered(CallerAnswer::JudgeRejected("x".into())),
                403,
                "JUDGE_REJECTED",
                "policy_violation",
            ),
            (
                answered(CallerAnswer::PathNotAllowed("x".into())),
                403,
                "PATH_NOT_ALLOWED",
                "policy_violation",
            ),
            (
                answered(CallerAnswer::TenantMismatch("x".into())),
                403,
                "TENANT_MISMATCH",
                "error",
            ),
            (
                answered(CallerAnswer::ContextNotAllowed),
                403,
                "CONTEXT_NOT_ALLOWED",
                "policy_violation",
            ),
            (
                answered(CallerAnswer::ContextClosed("x".into())),
                403,
                "CONTEXT_CLOSED",
                "policy_violation",
            ),
            (
                answered(CallerAnswer::NotImplemented("x".into())),
                501,
                "NOT_IMPLEMENTED",
                "error",
            ),
            (
                answered(CallerAnswer::EdgeUnavailable("x".into())),
                503,
                "EDGE_UNAVAILABLE",
                "error",
            ),
            (
                answered(CallerAnswer::Internal(InternalFailure::Server)),
                500,
                "INTERNAL_ERROR",
                "error",
            ),
            (
                answered(CallerAnswer::Internal(InternalFailure::Upstream)),
                503,
                "UPSTREAM_UNAVAILABLE",
                "error",
            ),
            (
                answered(CallerAnswer::Internal(InternalFailure::Unavailable)),
                503,
                "SERVICE_UNAVAILABLE",
                "error",
            ),
        ]);
        for (error, http_status, code, status) in cases {
            let refusal = error.refusal();
            assert_eq!(refusal.http_status, http_status, "{error:?}");
            assert_eq!(refusal.code, code, "{error:?}");
            assert_eq!(refusal.status, status, "{error:?}");
            let internal = matches!(
                code,
                "INTERNAL_ERROR" | "UPSTREAM_UNAVAILABLE" | "SERVICE_UNAVAILABLE"
            );
            assert_eq!(refusal.internal, internal, "{error:?}");
            assert!(
                !refusal.message.contains("Mk7-"),
                "a refusal's message carried detail the caller did not send: {error:?} -> {}",
                refusal.message
            );
        }
    }

    /// A call under a closed context reads which layer and why; any other
    /// failed lookup stays in the log (zaru ITEM-2125).
    #[test]
    fn a_call_under_a_closed_context_is_told_the_reason() {
        let closed = crate::domain::node_config::ClosedContext {
            name: "npm-only".to_string(),
            reason: "the layer `global` cannot be read: unknown field".to_string(),
        };
        let refusal = SealSessionError::context_unread(closed.into()).refusal();
        assert_eq!((refusal.http_status, refusal.code), (403, "CONTEXT_CLOSED"));
        for part in ["npm-only", "the layer `global`", "unknown field"] {
            assert!(refusal.message.contains(part), "{}", refusal.message);
        }

        let refusal =
            SealSessionError::context_unread(anyhow::anyhow!("Mk7-shown-detail")).refusal();
        assert_eq!(refusal.code, "SERVICE_UNAVAILABLE");
        assert!(!refusal.message.contains("Mk7-"), "{}", refusal.message);
    }

    /// ADR-111 (aegis-architecture ITEM-346): a person's session in a team
    /// they switched to has its team access read again at each call.
    #[test]
    fn a_persons_session_in_a_team_they_switched_to_is_read_again_at_each_call() {
        use crate::domain::iam::{IdentityKind, ZaruTier};
        const TEAM: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
        const PERSON: &str = "4c1d0000-team-member";
        let team = TenantId::new(TEAM).unwrap();
        let own = TenantId::for_consumer_user(PERSON).unwrap();
        let consumer = || {
            Some(IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: TenantId::for_consumer_user(PERSON).unwrap(),
            })
        };
        let session = |tenant: &TenantId, kind: Option<IdentityKind>| {
            SealSession::new(
                AgentId::new(),
                ExecutionId::new(),
                vec![],
                "token".to_string(),
                SecurityContext {
                    name: "ctx".to_string(),
                    description: "ctx".to_string(),
                    capabilities: vec![],
                    deny_list: vec![],
                    metadata: SecurityContextMetadata {
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                        version: 1,
                    },
                },
                tenant.clone(),
            )
            .with_caller_identity_kind(kind)
        };

        assert!(
            session(&team, consumer()).acts_in_switched_team(),
            "a consumer in a team"
        );
        assert!(
            session(
                &team,
                Some(IdentityKind::TenantUser {
                    tenant_slug: "acme".to_string()
                })
            )
            .acts_in_switched_team(),
            "another realm's user in a team"
        );
        assert!(
            !session(&own, consumer()).acts_in_switched_team(),
            "a consumer in their own workspace"
        );
    }

    /// ADR-111: a session that acts in a team with no person's switch into
    /// it has the colony's status read again at each call. An operator's
    /// session is not read.
    #[test]
    fn a_session_in_a_team_with_no_switch_has_the_colonys_status_read_at_each_call() {
        use crate::domain::iam::{AegisRole, IdentityKind, ZaruTier};
        use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
        const TEAM: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
        let team = TenantId::new(TEAM).unwrap();
        let session = |tenant: &TenantId, kind: Option<IdentityKind>| {
            SealSession::new(
                AgentId::new(),
                ExecutionId::new(),
                vec![],
                "token".to_string(),
                SecurityContext {
                    name: "ctx".to_string(),
                    description: "ctx".to_string(),
                    capabilities: vec![],
                    deny_list: vec![],
                    metadata: SecurityContextMetadata {
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                        version: 1,
                    },
                },
                tenant.clone(),
            )
            .with_caller_identity_kind(kind)
        };
        let of_the_teams_realm = || {
            Some(IdentityKind::TenantUser {
                tenant_slug: TEAM.to_string(),
            })
        };
        let service_account = || {
            Some(IdentityKind::ServiceAccount {
                client_id: "svc".to_string(),
            })
        };
        let workload = WorkloadInitiator {
            binding: MachineTokenBinding {
                id: Uuid::from_u128(0x5eed_0001),
                revision: 3,
            },
            issuer: Uuid::from_u128(0x5eed_0002),
            src: serde_json::json!({ "repository": "acme/app" }),
        };
        let workload_kind = workload
            .identity(&workload.subject(&team), &team)
            .identity_kind;

        let own = session(&team, of_the_teams_realm());
        assert!(
            own.acts_in_team_with_no_switch(),
            "a user of the team's own realm"
        );
        assert!(
            !own.acts_in_switched_team(),
            "a user of the team's own realm has no membership to read"
        );
        assert!(
            session(&team, service_account()).acts_in_team_with_no_switch(),
            "a service account"
        );
        assert!(
            session(&team, Some(workload_kind))
                .with_workload(workload)
                .acts_in_team_with_no_switch(),
            "a workload"
        );
        assert!(
            !session(
                &team,
                Some(IdentityKind::ConsumerUser {
                    zaru_tier: ZaruTier::Pro,
                    tenant_id: TenantId::for_consumer_user("4c1d0000-team-member").unwrap(),
                })
            )
            .acts_in_team_with_no_switch(),
            "a consumer who switched is read as a member"
        );
        assert!(
            !session(
                &team,
                Some(IdentityKind::Operator {
                    aegis_role: AegisRole::Admin
                })
            )
            .acts_in_team_with_no_switch(),
            "an operator"
        );
        assert!(
            !session(&team, service_account())
                .with_operator_escalation(SealOperatorEscalation {
                    escalation_id: Uuid::new_v4(),
                    aegis_role: AegisRole::Operator,
                    left_workspace: None,
                })
                .acts_in_team_with_no_switch(),
            "a session bound to an operator escalation"
        );
        assert!(
            !session(&TenantId::system(), service_account()).acts_in_team_with_no_switch(),
            "a service account outside a team"
        );
    }

    /// The two answers to a call of such a session (ADR-111): 402
    /// `COLONY_SUSPENDED` and 403 `NOT_A_TEAM_MEMBER`, each a fixed sentence
    /// that holds none of the detail the log is shown.
    #[test]
    fn the_team_session_refusals_answer_their_rows() {
        let answered = |a: CallerAnswer| {
            SealSessionError::SessionInactive(SessionStatus::Revoked {
                reason: "Mk7-shown-detail".into(),
            })
            .answered(a)
        };
        for (error, http_status, code, message) in [
            (
                answered(CallerAnswer::ColonySuspended),
                402,
                "COLONY_SUSPENDED",
                COLONY_SUSPENDED_MESSAGE,
            ),
            (
                answered(CallerAnswer::NotATeamMember),
                403,
                "NOT_A_TEAM_MEMBER",
                NOT_A_TEAM_MEMBER_MESSAGE,
            ),
        ] {
            let refusal = error.refusal();
            assert_eq!(refusal.http_status, http_status, "{error:?}");
            assert_eq!(refusal.code, code, "{error:?}");
            assert_eq!(refusal.status, "error", "{error:?}");
            assert!(!refusal.internal, "{error:?}");
            assert_eq!(refusal.message, message, "{error:?}");
            assert_eq!(refusal.needs, None, "{error:?}");
        }
    }

    /// DEC-35: which errors are a fault of the platform's own for an agent's
    /// run. Everything the agent can act on keeps its own text.
    #[test]
    fn only_an_internal_error_with_an_internal_answer_is_a_platform_fault() {
        let fault = || SealSessionError::InternalError("detail".to_string());
        let internal = |class| fault().answered(CallerAnswer::Internal(class));
        for (error, class) in [
            (fault(), Some(InternalFailure::Server)),
            (
                internal(InternalFailure::Server),
                Some(InternalFailure::Server),
            ),
            (
                internal(InternalFailure::Upstream),
                Some(InternalFailure::Upstream),
            ),
            (
                internal(InternalFailure::Unavailable),
                Some(InternalFailure::Unavailable),
            ),
            (
                fault().answered(CallerAnswer::CredentialChannelNotConfidential),
                Some(InternalFailure::Unavailable),
            ),
            (
                fault().answered(CallerAnswer::NotFound("no such file".to_string())),
                None,
            ),
            (
                fault().answered(CallerAnswer::JudgeRejected("rejected".to_string())),
                None,
            ),
            (
                SealSessionError::NotFound("no volume".to_string())
                    .answered(CallerAnswer::Internal(InternalFailure::Server)),
                None,
            ),
            (SealSessionError::InvalidArguments("x".to_string()), None),
            (SealSessionError::UpstreamUnavailable("x".to_string()), None),
            (SealSessionError::JudgeTimeout("x".to_string()), None),
            (SealSessionError::ConfigurationError("x".to_string()), None),
        ] {
            assert_eq!(error.platform_fault(), class, "{error:?}");
        }
    }

    /// DEC-35: the sentence names the request id and says what the call may
    /// have done.
    #[test]
    fn a_platform_faults_sentence_says_what_the_call_may_have_done() {
        let id = Uuid::new_v4();
        for (class, done) in [
            (InternalFailure::Server, "may have taken effect in part"),
            (InternalFailure::Upstream, "may have taken effect in part"),
            (InternalFailure::Unavailable, "Nothing was done"),
        ] {
            let sentence = class.sentence_for_a_run(id);
            assert!(sentence.contains(done), "{class:?}: {sentence}");
            assert!(
                sentence.ends_with(&format!("(request id {id})")),
                "{class:?}: {sentence}"
            );
        }
    }

    /// R4: the policy refusal keeps 675984dc's words; a 429 carries ADR-072
    /// §9's numbers.
    #[test]
    fn a_policy_refusal_keeps_its_words_and_a_rate_limit_its_numbers() {
        let refusal = SealSessionError::PolicyViolation(PolicyViolation::ToolNotAllowed {
            tool_name: "aegis.system.info".to_string(),
            allowed_tools: vec!["zaru.*".to_string()],
        })
        .refusal();
        assert_eq!(
            refusal.message,
            "Policy violation: tool 'aegis.system.info' is not allowed; permitted tools: [zaru.*]"
        );
        let limited = SealSessionError::PolicyViolation(PolicyViolation::RateLimitExceeded {
            resource_type: "tool_call".into(),
            bucket: "per_minute".into(),
            limit: 60,
            current: 61,
            retry_after_seconds: 12,
        })
        .refusal();
        assert_eq!(
            limited.message,
            "Rate limit exceeded: your limit of tool calls a minute (60) is reached. Try again in 12 seconds."
        );
        let named = SealSessionError::PolicyViolation(PolicyViolation::RateLimitExceeded {
            resource_type: "web.search".into(),
            bucket: "unknown".into(),
            limit: 0,
            current: 0,
            retry_after_seconds: 60,
        })
        .refusal();
        assert_eq!(
            named.message,
            "Rate limit exceeded for calls of web.search. Try again in 1 minute."
        );
        assert_eq!(
            limited.rate_limit,
            Some(RateLimitHint {
                limit: 60,
                remaining: 0,
                retry_after_seconds: 12
            })
        );
    }

    /// R6: what the inner loop and the log see of an answered refusal is the
    /// error it was built from, unchanged.
    #[test]
    fn an_answered_refusal_shows_the_error_it_was_built_from() {
        let shown = SealSessionError::InternalError("not found: /aegis/volumes/v/f".into());
        let answered = shown
            .clone()
            .answered(CallerAnswer::NotFound("file 'f' not found".into()));
        assert_eq!(answered.to_string(), shown.to_string());
    }

    /// AEGIS ADR-132 H3, H5, H8 and ADR-035's four rows for them: each
    /// refusal the SEAL gateway relays, or the orchestrator builds for a
    /// remote tool, answers its own code, status and class; the channel's
    /// refusal is internal and says only its class's fixed sentence.
    #[test]
    fn the_remote_tool_refusals_answer_their_rows() {
        let answered = |a: CallerAnswer| {
            SealSessionError::InternalError("Mk7-shown-detail".into()).answered(a)
        };
        let message = "This tool needs your own credential for 'srv', granted to this agent.";
        for (error, http_status, code, status, internal, text) in [
            (
                answered(CallerAnswer::CredentialBindingRequired {
                    message: message.into(),
                }),
                403,
                "CREDENTIAL_BINDING_REQUIRED",
                "policy_violation",
                false,
                message,
            ),
            (
                answered(CallerAnswer::ConnectionNotInProfile(
                    "The profile does not name your GitHub.".into(),
                )),
                403,
                "CONNECTION_NOT_IN_PROFILE",
                "policy_violation",
                false,
                "The profile does not name your GitHub.",
            ),
            (
                answered(CallerAnswer::CredentialRejected {
                    message: "The 'srv' server refused your stored credential.".into(),
                }),
                403,
                "CREDENTIAL_REJECTED",
                "error",
                false,
                "The 'srv' server refused your stored credential.",
            ),
            (
                answered(CallerAnswer::RemoteToolError("page not found".into())),
                422,
                "REMOTE_TOOL_ERROR",
                "error",
                false,
                "page not found",
            ),
            (
                answered(CallerAnswer::LimitExceeded("larger than 100 bytes".into())),
                403,
                "LIMIT_EXCEEDED",
                "policy_violation",
                false,
                "larger than 100 bytes",
            ),
            (
                answered(CallerAnswer::CredentialChannelNotConfidential),
                503,
                "CREDENTIAL_CHANNEL_NOT_CONFIDENTIAL",
                "error",
                true,
                SERVICE_UNAVAILABLE_MESSAGE,
            ),
            (
                answered(CallerAnswer::ExecutionBoundSession),
                403,
                "EXECUTION_BOUND_SESSION",
                "policy_violation",
                false,
                EXECUTION_BOUND_SESSION_MESSAGE,
            ),
        ] {
            let refusal = error.refusal();
            assert_eq!(refusal.http_status, http_status, "{error:?}");
            assert_eq!(refusal.code, code, "{error:?}");
            assert_eq!(refusal.status, status, "{error:?}");
            assert_eq!(refusal.internal, internal, "{error:?}");
            assert_eq!(refusal.message, text, "{error:?}");
        }
    }
}
