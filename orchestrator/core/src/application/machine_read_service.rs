// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The machine read (AEGIS ADR-164 W7, W8)
//!
//! One field of one secret in the binding tenant's `secrets/` store,
//! answered to the holder of an issued machine token whose binding grants
//! that `<path>#<field>`, once per token. In order:
//!
//! 1. The token is verified, its binding re-read at the token's revision:
//!    an invalid token is `machine_token_invalid` and is not audited (no
//!    tenant is known); a withdrawn binding is `binding_withdrawn`.
//! 2. The token's call budget (30 a minute).
//! 3. The request, `{"path", "field"}`.
//! 4. The grant: `<path>#<field>` is one of the binding's `vault_paths`.
//!    Only after it passes can a missing secret be told apart, so the read
//!    can't be used to probe which paths exist.
//! 5. The once-per-token guard: `(jti, path, field)` is recorded first; a
//!    token that has read it is `already_read`. A read that fails after
//!    this has still spent it: the caller exchanges a fresh token.
//! 6. The value and its KV version, from the tenant's store.
//! 7. The audit row, before the answer. A failed write is
//!    `vault_unavailable`, and no value is answered.
//!
//! The value is a
//! [`SensitiveString`](crate::domain::secrets::SensitiveString) until the
//! answer's body is built. It is never logged, traced, published or
//! audited: the row carries the KV version and the subject token's
//! fingerprint, never a function of the value.

use std::sync::Arc;

use serde_json::json;

use crate::application::secret_write_service::SecretStoreKind;
use crate::application::workload_identity_exchange::{MachineTokenRefusal, MachineTokenVerifier};
use crate::domain::machine_read::{
    granted, parse_machine_read, MachineReadAnswer, MachineReadReason, MachineReadRefusal,
    MachineReadRequest, MachineTokenReadStore, READ_GUARD_MARGIN_SECONDS,
};
use crate::domain::secrets::{SecretStore, SecretsError};
use crate::domain::workload_identity::binding_target;
use crate::domain::workload_identity_exchange::{
    MachineTokenClaims, WorkloadAuditAction, WorkloadAuditLog, WorkloadAuditRow,
};
use crate::infrastructure::rate_limit::exchange_limits::MachineCallLimits;

/// Answers machine reads.
pub struct MachineReadService {
    verifier: Arc<MachineTokenVerifier>,
    reads: Arc<dyn MachineTokenReadStore>,
    audit: Arc<dyn WorkloadAuditLog>,
    vault: Arc<dyn SecretStore>,
    limits: Arc<MachineCallLimits>,
}

impl MachineReadService {
    pub fn new(
        verifier: Arc<MachineTokenVerifier>,
        reads: Arc<dyn MachineTokenReadStore>,
        audit: Arc<dyn WorkloadAuditLog>,
        vault: Arc<dyn SecretStore>,
        limits: Arc<MachineCallLimits>,
    ) -> Self {
        Self {
            verifier,
            reads,
            audit,
            vault,
            limits,
        }
    }

    /// Answer one read: `bearer` is the presented machine token, `body` the
    /// request.
    pub async fn read(
        &self,
        bearer: Option<&str>,
        body: &[u8],
    ) -> Result<MachineReadAnswer, MachineReadRefusal> {
        use MachineReadReason::*;
        let Some(token) = bearer else {
            tracing::info!("machine read refused: no machine token was presented");
            return Err(MachineReadRefusal::new(MachineTokenInvalid));
        };
        let verified = match self.verifier.verify(token).await {
            Ok(verified) => verified,
            Err(MachineTokenRefusal::Invalid(why)) => {
                tracing::info!(check = why, "machine read refused: the token is not valid");
                return Err(MachineReadRefusal::new(MachineTokenInvalid));
            }
            Err(MachineTokenRefusal::Unavailable(e)) => {
                tracing::warn!(error = %e, "machine read: the token could not be verified");
                return Err(MachineReadRefusal::new(VaultUnavailable));
            }
            Err(MachineTokenRefusal::BindingWithdrawn(claims)) => {
                return self
                    .refused(&claims, None, MachineReadRefusal::new(BindingWithdrawn))
                    .await;
            }
        };
        let claims = &verified.claims;
        if !self.limits.admit(&claims.jti) {
            return self
                .refused(claims, None, MachineReadRefusal::new(RateLimited))
                .await;
        }
        let request = match parse_machine_read(body) {
            Ok(request) => request,
            Err(refusal) => return self.refused(claims, None, refusal).await,
        };
        let entry = request.entry();
        if !granted(&verified.binding.spec, &request) {
            let refusal = MachineReadRefusal::about(PathNotGranted, &entry);
            return self.refused(claims, Some(&request), refusal).await;
        }
        let guard_until = chrono::DateTime::from_timestamp(claims.exp, 0)
            .unwrap_or_else(chrono::Utc::now)
            + chrono::Duration::seconds(READ_GUARD_MARGIN_SECONDS);
        match self
            .reads
            .claim(&claims.jti, &request.path, &request.field, guard_until)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                let refusal = MachineReadRefusal::about(AlreadyRead, &entry);
                return self.refused(claims, Some(&request), refusal).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "machine read: the once-per-token guard could not be written");
                let refusal = MachineReadRefusal::new(VaultUnavailable);
                return self.refused(claims, Some(&request), refusal).await;
            }
        }
        let at = match SecretStoreKind::Workspace.location(&verified.tenant, &request.path) {
            Ok(at) => at,
            Err(e) => {
                tracing::warn!(error = %e, "machine read: a granted path has no place in the store");
                let refusal = MachineReadRefusal::new(VaultUnavailable);
                return self.refused(claims, Some(&request), refusal).await;
            }
        };
        let (value, version) = match self
            .vault
            .read_versioned(&at.effective_mount(), at.path())
            .await
        {
            Ok(mut secret) => match secret.values.remove(&request.field) {
                Some(value) => (value, secret.version),
                None => {
                    let refusal = MachineReadRefusal::about(SecretNotFound, &entry);
                    return self.refused(claims, Some(&request), refusal).await;
                }
            },
            Err(SecretsError::SecretNotFound { .. }) => {
                let refusal = MachineReadRefusal::about(SecretNotFound, &entry);
                return self.refused(claims, Some(&request), refusal).await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "machine read: the vault could not be read");
                let refusal = MachineReadRefusal::new(VaultUnavailable);
                return self.refused(claims, Some(&request), refusal).await;
            }
        };
        let row = audit_row(
            WorkloadAuditAction::MachineValueRead,
            claims,
            Some(&request),
            Some(version),
            "read",
        );
        if let Err(e) = self.audit.append(&row).await {
            tracing::warn!(error = %e, "the machine read's audit row could not be written; no value is answered");
            return Err(MachineReadRefusal::new(VaultUnavailable));
        }
        Ok(MachineReadAnswer {
            path: request.path,
            field: request.field,
            version,
            value,
        })
    }

    /// Audit `refusal` of the token with `claims` and answer it; a failed
    /// audit write answers `vault_unavailable` instead.
    async fn refused(
        &self,
        claims: &MachineTokenClaims,
        request: Option<&MachineReadRequest>,
        refusal: MachineReadRefusal,
    ) -> Result<MachineReadAnswer, MachineReadRefusal> {
        let row = audit_row(
            WorkloadAuditAction::MachineValueRefused,
            claims,
            request,
            None,
            refusal.reason.code(),
        );
        if let Err(e) = self.audit.append(&row).await {
            tracing::warn!(error = %e, "the machine read's refusal could not be audited");
            return Err(MachineReadRefusal::new(MachineReadReason::VaultUnavailable));
        }
        Err(refusal)
    }
}

/// The read's audit row (W8): path, field, KV version, binding, `src`,
/// `src_fp`, token `jti`, outcome. Never a value, nor any function of one.
fn audit_row(
    action: WorkloadAuditAction,
    claims: &MachineTokenClaims,
    request: Option<&MachineReadRequest>,
    version: Option<u64>,
    outcome: &str,
) -> WorkloadAuditRow {
    WorkloadAuditRow {
        actor_id: claims.sub.clone(),
        action,
        target_resource: binding_target(claims.binding.id),
        after_state: json!({
            "tenant_id": claims.tenant_id,
            "path": request.map(|r| r.path.as_str()),
            "field": request.map(|r| r.field.as_str()),
            "version": version,
            "binding": {
                "id": claims.binding.id,
                "revision": claims.binding.revision,
            },
            "src": claims.src,
            "src_fp": claims.src_fp,
            "token_jti": claims.jti,
            "outcome": outcome,
        }),
    }
}

#[cfg(test)]
#[path = "machine_read_service_tests.rs"]
mod tests;
