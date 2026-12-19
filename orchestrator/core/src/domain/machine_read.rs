// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The machine read (AEGIS ADR-164 W7)
//!
//! `POST /v1/vault/machine-read` answers one field of one secret in the
//! binding tenant's `secrets/` store to the holder of an issued machine
//! token, when the binding grants that `<path>#<field>`. Each token reads
//! each granted path and field once.
//!
//! This module holds what the read decides with: the request, its refusals
//! and their sentences, the grant check, the once-per-token guard, and the
//! answer, whose value stays a [`SensitiveString`] until its body is built.

use std::collections::BTreeMap;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::domain::repository::RepositoryError;
use crate::domain::secrets::SensitiveString;
use crate::domain::workload_identity::BindingSpec;

/// The largest read request body taken, in bytes.
pub const MAX_MACHINE_READ_BODY_BYTES: usize = 4 * 1024;

/// How long a read's guard row outlives its token.
pub const READ_GUARD_MARGIN_SECONDS: i64 = 60;

/// Why a machine read is refused: each with its status, error and stable
/// code, in the exchange's body shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineReadReason {
    ReadMalformed,
    MachineTokenInvalid,
    PathNotGranted,
    BindingWithdrawn,
    SecretNotFound,
    AlreadyRead,
    RateLimited,
    VaultUnavailable,
}

impl MachineReadReason {
    pub fn status(&self) -> u16 {
        match self {
            Self::ReadMalformed => 400,
            Self::MachineTokenInvalid => 401,
            Self::PathNotGranted | Self::BindingWithdrawn => 403,
            Self::SecretNotFound => 404,
            Self::AlreadyRead => 409,
            Self::RateLimited => 429,
            Self::VaultUnavailable => 503,
        }
    }

    /// The `error` member: RFC 6750's for a bearer-protected resource where
    /// it has one.
    pub fn error(&self) -> &'static str {
        match self {
            Self::ReadMalformed => "invalid_request",
            Self::MachineTokenInvalid => "invalid_token",
            Self::PathNotGranted => "insufficient_scope",
            Self::BindingWithdrawn => "access_denied",
            Self::SecretNotFound => "not_found",
            Self::AlreadyRead => "already_used",
            Self::RateLimited => "slow_down",
            Self::VaultUnavailable => "temporarily_unavailable",
        }
    }

    /// The stable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::ReadMalformed => "read_malformed",
            Self::MachineTokenInvalid => "machine_token_invalid",
            Self::PathNotGranted => "path_not_granted",
            Self::BindingWithdrawn => "binding_withdrawn",
            Self::SecretNotFound => "secret_not_found",
            Self::AlreadyRead => "already_read",
            Self::RateLimited => "rate_limited",
            Self::VaultUnavailable => "vault_unavailable",
        }
    }

    /// The sentence shown verbatim, naming `entry` (`<path>#<field>`) where
    /// the refusal is about one.
    pub fn sentence(&self, entry: &str) -> String {
        match self {
            Self::ReadMalformed => {
                "The read request must be a JSON object with a string path and field.".to_string()
            }
            Self::MachineTokenInvalid => "The machine token is not valid: its signature, expiry, \
                 type or audience is wrong. Exchange a fresh token."
                .to_string(),
            Self::PathNotGranted => format!("This identity may not read {entry}."),
            Self::BindingWithdrawn => "The binding this token was issued under has been \
                 removed, deactivated or changed. Exchange a fresh token."
                .to_string(),
            Self::SecretNotFound => format!("No secret is stored at {entry}."),
            Self::AlreadyRead => {
                format!("This token has already read {entry}. Exchange a fresh token.")
            }
            Self::RateLimited => {
                "Too many calls with this token. Try again in a moment.".to_string()
            }
            Self::VaultUnavailable => "The vault is unavailable. Try again shortly.".to_string(),
        }
    }
}

/// A refusal and the sentence it answers with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineReadRefusal {
    pub reason: MachineReadReason,
    pub description: String,
}

impl MachineReadRefusal {
    /// A refusal that names no path.
    pub fn new(reason: MachineReadReason) -> Self {
        Self::about(reason, "")
    }

    /// A refusal about `entry`, `<path>#<field>`.
    pub fn about(reason: MachineReadReason, entry: &str) -> Self {
        Self {
            reason,
            description: reason.sentence(entry),
        }
    }

    /// The exchange's refusal body: `error`, `error_description`, `reason`.
    pub fn body(&self) -> Value {
        json!({
            "error": self.reason.error(),
            "error_description": self.description,
            "reason": self.reason.code(),
        })
    }
}

/// A read request: `{"path", "field"}`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineReadRequest {
    pub path: String,
    pub field: String,
}

impl MachineReadRequest {
    /// `<path>#<field>`, as a binding's `vault_paths` names it.
    pub fn entry(&self) -> String {
        format!("{}#{}", self.path, self.field)
    }
}

/// The request in `body`, or `read_malformed`.
pub fn parse_machine_read(body: &[u8]) -> Result<MachineReadRequest, MachineReadRefusal> {
    let malformed = || MachineReadRefusal::new(MachineReadReason::ReadMalformed);
    if body.len() > MAX_MACHINE_READ_BODY_BYTES {
        return Err(malformed());
    }
    let request: MachineReadRequest = serde_json::from_slice(body).map_err(|_| malformed())?;
    if request.path.is_empty() || request.field.is_empty() {
        return Err(malformed());
    }
    Ok(request)
}

/// Whether `binding` grants reading `request`: its `<path>#<field>` is one
/// of the binding's `vault_paths`, exactly.
pub fn granted(binding: &BindingSpec, request: &MachineReadRequest) -> bool {
    let entry = request.entry();
    binding.vault_paths.contains(&entry)
}

/// A value read: the answer's body is built from it alone.
#[derive(Debug, Clone)]
pub struct MachineReadAnswer {
    pub path: String,
    pub field: String,
    /// The KV version the value was read at.
    pub version: u64,
    pub value: SensitiveString,
}

impl MachineReadAnswer {
    /// `{"path", "field", "version", "value"}`: the one place the value
    /// leaves its `SensitiveString`.
    pub fn body(&self) -> Value {
        json!({
            "path": self.path,
            "field": self.field,
            "version": self.version,
            "value": self.value.expose(),
        })
    }
}

/// The once-per-token guard: `(token jti, path, field)` reads already made,
/// shared by every core member.
#[async_trait]
pub trait MachineTokenReadStore: Send + Sync {
    /// Record the read of `path#field` by the token `token_jti` until
    /// `expires_at`. `true` when it was not yet recorded; `false` when it
    /// was (the token has read it).
    async fn claim(
        &self,
        token_jti: &str,
        path: &str,
        field: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError>;

    /// Delete every read whose `expires_at` has passed; how many went.
    async fn delete_expired(&self, now: DateTime<Utc>) -> Result<u64, RepositoryError>;
}

/// The guard in process: for tests and a node with no database.
#[derive(Default)]
pub struct InMemoryMachineTokenReadStore {
    reads: parking_lot::Mutex<BTreeMap<(String, String, String), DateTime<Utc>>>,
}

impl InMemoryMachineTokenReadStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl MachineTokenReadStore for InMemoryMachineTokenReadStore {
    async fn claim(
        &self,
        token_jti: &str,
        path: &str,
        field: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let key = (token_jti.to_string(), path.to_string(), field.to_string());
        let mut reads = self.reads.lock();
        if reads.contains_key(&key) {
            return Ok(false);
        }
        reads.insert(key, expires_at);
        Ok(true)
    }

    async fn delete_expired(&self, now: DateTime<Utc>) -> Result<u64, RepositoryError> {
        let mut reads = self.reads.lock();
        let before = reads.len();
        reads.retain(|_, expires_at| *expires_at > now);
        Ok((before - reads.len()) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_request_is_a_path_and_a_field_and_nothing_else() {
        assert_eq!(
            parse_machine_read(br#"{"path":"deploy/cloudflare","field":"token"}"#).unwrap(),
            MachineReadRequest {
                path: "deploy/cloudflare".into(),
                field: "token".into()
            }
        );
        for bad in [
            &br#"{"path":"deploy/cloudflare"}"#[..],
            br#"{"path":"a","field":"b","version":2}"#,
            br#"{"path":"","field":"b"}"#,
            br#"{"path":1,"field":"b"}"#,
            b"path=a&field=b",
        ] {
            assert_eq!(
                parse_machine_read(bad).unwrap_err().reason,
                MachineReadReason::ReadMalformed,
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn each_refusal_has_its_status_and_code_and_names_no_record() {
        for (reason, status, code) in [
            (
                MachineReadReason::MachineTokenInvalid,
                401,
                "machine_token_invalid",
            ),
            (MachineReadReason::PathNotGranted, 403, "path_not_granted"),
            (
                MachineReadReason::BindingWithdrawn,
                403,
                "binding_withdrawn",
            ),
            (MachineReadReason::AlreadyRead, 409, "already_read"),
            (MachineReadReason::SecretNotFound, 404, "secret_not_found"),
            (
                MachineReadReason::VaultUnavailable,
                503,
                "vault_unavailable",
            ),
        ] {
            assert_eq!((reason.status(), reason.code()), (status, code));
            assert!(!reason.sentence("a#b").contains("ADR"));
        }
        assert_eq!(
            MachineReadRefusal::about(MachineReadReason::AlreadyRead, "deploy/cf#token")
                .description,
            "This token has already read deploy/cf#token. Exchange a fresh token."
        );
    }

    #[tokio::test]
    async fn a_token_claims_each_path_and_field_once() {
        let store = InMemoryMachineTokenReadStore::new();
        let later = Utc::now() + chrono::Duration::seconds(60);
        assert!(store.claim("j1", "a", "f", later).await.unwrap());
        assert!(!store.claim("j1", "a", "f", later).await.unwrap());
        assert!(store.claim("j1", "a", "g", later).await.unwrap());
        assert!(store.claim("j2", "a", "f", later).await.unwrap());
    }
}
