// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A machine token at `/v1/seal/attest` (AEGIS ADR-164 W6, W8).
//!
//! The exchanged token is verified and its binding read as it stands. It
//! becomes a SEAL session of the workload: no person, the binding's workspace,
//! its profile bounding every call and its security context the only one the
//! session may name, ending no later than the token. Each session attested
//! writes one `identity.session_attested` row, which ties the session to the
//! commit and run the token came from.
//!
//! The `aegis_` key branch of the route, and every other credential, never
//! reach this module.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::json;

use crate::application::person_tier::PersonTiers;
use crate::application::workload_identity_exchange::{MachineTokenRefusal, MachineTokenVerifier};
use crate::application::workload_session::{WorkloadSessions, WorkloadStanding};
use crate::domain::iam::{RealmKind, UserIdentity, ZaruTier};
use crate::domain::repository::RepositoryError;
use crate::domain::seal_session::AttestingCredential;
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::{binding_target, context_within_tier, Binding};
use crate::domain::workload_identity_exchange::{
    MachineTokenClaims, WorkloadAuditAction, WorkloadAuditLog, WorkloadAuditRow, WorkloadInitiator,
    MACHINE_TOKEN_TYP,
};
use crate::infrastructure::seal::attestation::{AttestationRequest, AttestedWorkload};

/// Whether a Bearer value is a machine token: a JWT whose header's `typ` is
/// `aegis-machine+jwt`. Read before anything is verified, to choose the
/// branch; [`WorkloadAttestor::admit`] verifies it.
pub fn is_machine_token(bearer: &str) -> bool {
    use base64::Engine;
    let Some(header) = bearer.split('.').next() else {
        return false;
    };
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(header)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|header| {
            header
                .get("typ")
                .and_then(|typ| typ.as_str())
                .map(|typ| typ == MACHINE_TOKEN_TYP)
        })
        .unwrap_or(false)
}

/// Why a machine token does not attest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkloadAttestRefusal {
    /// A bad signature, an expired token, a wrong `typ`, `aud` or `iss`.
    Invalid(&'static str),
    /// The binding is gone, inactive or revised, its issuer withdrawn, or
    /// its profile deleted.
    Withdrawn,
    /// The registry, the profiles or Transit could not be read.
    Unavailable(String),
    /// The binding's context carries a Zaru tier above its owner's tier as
    /// it stands now (ADR-164 W1 and Trigger clause 11): the owner moved to
    /// a lower tier after putting it. The sentence says so.
    TierExceeded(String),
}

/// A verified machine token whose binding stands: what its session is.
#[derive(Debug, Clone)]
pub struct AdmittedWorkload {
    pub claims: MachineTokenClaims,
    pub tenant: TenantId,
    pub binding: Binding,
    pub initiator: WorkloadInitiator,
}

impl AdmittedWorkload {
    /// The workload as the session's caller: its subject, in its workspace,
    /// never an operator.
    pub fn identity(&self) -> UserIdentity {
        self.initiator.identity(&self.claims.sub, &self.tenant)
    }

    /// The credential the session records: the binding and its profile.
    pub fn credential(&self) -> AttestingCredential {
        AttestingCredential::Workload {
            profile: self.binding.spec.profile,
            binding: self.binding.id,
        }
    }

    /// The one security context the session may be attested under.
    pub fn security_context(&self) -> &str {
        &self.binding.spec.security_context
    }

    /// When the token, and so the session, ends.
    pub fn not_after(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(self.claims.exp, 0).unwrap_or_else(Utc::now)
    }

    /// The attestation service's request for this workload's session: the
    /// binding's workspace and context, the workload's subject, its kind and
    /// credential, ending by the token. A `zaru-*` context is attested at
    /// its own tier, which the binding's approved put chose; the realm is the
    /// workspace's people's, so no `aegis-system-*` context is ever admitted.
    pub fn attestation_request(
        &self,
        public_key_pem: String,
        workload_id: Option<String>,
        task_summary: Option<String>,
    ) -> AttestationRequest {
        let identity = self.identity();
        AttestationRequest {
            agent_id: None,
            execution_id: None,
            container_id: None,
            public_key_pem,
            security_context: Some(self.security_context().to_string()),
            principal_subject: Some(identity.sub.clone()),
            user_id: Some(identity.sub.clone()),
            caller_identity_kind: Some(identity.identity_kind),
            workload_id,
            zaru_tier: ZaruTier::from_security_context_name(self.security_context())
                .map(|tier| tier.to_claim_str().to_string()),
            tenant_id: self.tenant.clone(),
            realm: RealmKind::Consumer,
            task_summary,
            attested_by: self.credential(),
            sign_in_client: None,
            key_scopes: None,
            workload: Some(AttestedWorkload {
                initiator: self.initiator.clone(),
                not_after: self.not_after(),
            }),
        }
    }
}

/// Admits machine tokens at `/v1/seal/attest` and records their sessions.
pub struct WorkloadAttestor {
    verifier: Arc<MachineTokenVerifier>,
    sessions: Arc<dyn WorkloadSessions>,
    audit: Arc<dyn WorkloadAuditLog>,
    /// Each person's tier, read at every attestation: the binding's context
    /// is capped at its owner's tier now (ADR-164 W1 and Trigger clause 11).
    /// The daemon always sets it; `None` caps nothing.
    tiers: Option<Arc<dyn PersonTiers>>,
}

impl WorkloadAttestor {
    pub fn new(
        verifier: Arc<MachineTokenVerifier>,
        sessions: Arc<dyn WorkloadSessions>,
        audit: Arc<dyn WorkloadAuditLog>,
    ) -> Self {
        Self {
            verifier,
            sessions,
            audit,
            tiers: None,
        }
    }

    /// Read each binding owner's tier from `tiers` at every attestation.
    pub fn with_person_tiers(mut self, tiers: Arc<dyn PersonTiers>) -> Self {
        self.tiers = Some(tiers);
        self
    }

    /// Refuse `binding` when its context carries a Zaru tier above its
    /// owner's (`created_by`) tier as it stands now. A tier that cannot be
    /// read refuses the attestation rather than guess.
    async fn within_owners_tier(&self, binding: &Binding) -> Result<(), WorkloadAttestRefusal> {
        let Some(tiers) = self.tiers.as_ref() else {
            return Ok(());
        };
        let tier = tiers
            .tier_of(&binding.created_by)
            .await
            .map_err(|e| WorkloadAttestRefusal::Unavailable(e.to_string()))?;
        context_within_tier(&binding.spec.security_context, &tier)
            .map_err(WorkloadAttestRefusal::TierExceeded)
    }

    /// Verify `token` and read its binding as it stands now.
    pub async fn admit(&self, token: &str) -> Result<AdmittedWorkload, WorkloadAttestRefusal> {
        let verified = self.verifier.verify(token).await.map_err(|e| match e {
            MachineTokenRefusal::Invalid(why) => WorkloadAttestRefusal::Invalid(why),
            MachineTokenRefusal::BindingWithdrawn(_) => WorkloadAttestRefusal::Withdrawn,
            MachineTokenRefusal::Unavailable(e) => WorkloadAttestRefusal::Unavailable(e),
        })?;
        let initiator = WorkloadInitiator::of_token(&verified.claims, verified.binding.issuer_id);
        match self.sessions.standing(&verified.tenant, &initiator).await {
            WorkloadStanding::Stands => {
                self.within_owners_tier(&verified.binding).await?;
                Ok(AdmittedWorkload {
                    claims: verified.claims,
                    tenant: verified.tenant,
                    binding: verified.binding,
                    initiator,
                })
            }
            WorkloadStanding::Withdrawn => Err(WorkloadAttestRefusal::Withdrawn),
            WorkloadStanding::Unavailable(e) => Err(WorkloadAttestRefusal::Unavailable(e)),
        }
    }

    /// The `identity.session_attested` row of a session attested for
    /// `admitted` (W8): the binding, its profile, the security context, the
    /// session, the token's `jti`, and the source claims (for GitHub the
    /// repository, commit, ref, workflow, run and its URL). Never a token.
    pub async fn record(
        &self,
        admitted: &AdmittedWorkload,
        session_id: Option<&str>,
    ) -> Result<(), RepositoryError> {
        self.audit
            .append(&WorkloadAuditRow {
                actor_id: admitted.claims.sub.clone(),
                action: WorkloadAuditAction::SessionAttested,
                target_resource: binding_target(admitted.binding.id),
                after_state: json!({
                    "tenant_id": admitted.tenant.as_str(),
                    "binding": {
                        "id": admitted.binding.id,
                        "revision": admitted.binding.revision,
                    },
                    "profile": admitted.binding.spec.profile,
                    "security_context": admitted.security_context(),
                    "session_id": session_id,
                    "token_jti": admitted.claims.jti,
                    "src": admitted.claims.src,
                    "src_fp": admitted.claims.src_fp,
                    "outcome": "attested",
                }),
            })
            .await
    }
}

#[cfg(test)]
#[path = "workload_attest_tests.rs"]
mod tests;
