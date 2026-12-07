// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A person's secrets, written by an agent on the person's answer to each
//! write: the `aegis.secret.*` tools' store, over the same two stores the
//! `/v1/workspace-secrets` and `/v1/host-state-secrets` routes write.
//!
//! A write's value never travels with its approval request. When the call
//! arrives it is taken out of the arguments and held here, in memory only,
//! under a random hold id the stored request names beside the value's length
//! and SHA-256 fingerprint. It is written when its person approves the
//! request, and dropped when the request is denied, refused by a standing
//! deny, or expires, or when the hold outlives the request's time to wait.
//! Nothing here logs, returns or stores a value anywhere but the vault.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::application::tool_approval_service::HeldValues;
use crate::domain::secrets::{AccessContext, SecretPath, SecretsError, SensitiveString};
use crate::domain::shared_kernel::TenantId;
use crate::domain::tool_approval::{ToolApprovalRequest, PENDING_APPROVAL_TTL_HOURS};
use crate::infrastructure::secrets_manager::SecretsManager;

/// The argument a stored write names its held value by.
pub const VALUE_HOLD_ARGUMENT: &str = "value_hold";

/// The largest value a write takes, in bytes.
pub const MAX_SECRET_VALUE_BYTES: usize = 64 * 1024;

const ACCESS: &str = "aegis-secret-tools";

/// Which of a tenant's two secret stores a call names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretStoreKind {
    /// `secrets/<path>`: what a workflow's container step names as
    /// `((secret.PATH#FIELD))`.
    Workspace,
    /// `host-states/<path>`: what a host state or a spoke names as
    /// `path#field`.
    HostState,
}

impl SecretStoreKind {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "workspace" => Ok(Self::Workspace),
            "host_state" => Ok(Self::HostState),
            other => Err(format!(
                "`store` {other:?} is not a store: \"workspace\" or \"host_state\""
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::HostState => "host_state",
        }
    }

    /// The path as a person reads it: `secrets/<path>` or `host-states/<path>`.
    pub fn shown(&self, path: &str) -> String {
        match self {
            Self::Workspace => format!("secrets/{path}"),
            Self::HostState => format!("host-states/{path}"),
        }
    }

    /// Where `path` lives in `tenant`'s own store, refusing a malformed path
    /// and, for the workspace store, a tenant that is no workspace's.
    pub fn location(&self, tenant: &TenantId, path: &str) -> Result<SecretPath, String> {
        let malformed = || {
            format!("{path:?} must be segments of letters, digits, '-', '_' or '.', with no '..'")
        };
        match self {
            Self::Workspace => {
                if !(tenant.is_team() || tenant.as_str().starts_with("u-")) {
                    return Err(
                        "workspace secrets belong to a person's or a team's workspace".to_string(),
                    );
                }
                crate::domain::workspace_secrets::SecretRef::parse(&format!("{path}#f"))
                    .map(|r| r.location(tenant))
                    .ok_or_else(malformed)
            }
            Self::HostState => {
                crate::domain::host_state::SecretRef::parse(&format!("{path}#f"))
                    .ok_or_else(malformed)?;
                Ok(crate::application::host_state_service::host_state_secret_path(tenant, path))
            }
        }
    }
}

/// Whether `field` is a field name a store takes.
pub fn valid_field(field: &str) -> bool {
    !field.is_empty()
        && field
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

/// A value's SHA-256 fingerprint, as lowercase hex: what a person compares,
/// never the value.
pub fn fingerprint(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

struct Held {
    tenant: TenantId,
    person: String,
    value: SensitiveString,
    at: Instant,
}

/// The tenant's secrets for the `aegis.secret.*` tools, and the values of
/// writes waiting for their person.
pub struct SecretWriteService {
    secrets: Arc<SecretsManager>,
    held: Mutex<HashMap<Uuid, Held>>,
    hold_for: Duration,
}

impl SecretWriteService {
    pub fn new(secrets: Arc<SecretsManager>) -> Self {
        Self {
            secrets,
            held: Mutex::new(HashMap::new()),
            hold_for: Duration::from_secs(PENDING_APPROVAL_TTL_HOURS as u64 * 3600),
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Held>> {
        let mut held = self
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let hold_for = self.hold_for;
        held.retain(|_, h| h.at.elapsed() < hold_for);
        held
    }

    /// Hold `value` for `person`'s write in `tenant`, answering its hold id.
    pub fn hold(&self, tenant: &TenantId, person: &str, value: SensitiveString) -> Uuid {
        let id = Uuid::new_v4();
        self.held().insert(
            id,
            Held {
                tenant: tenant.clone(),
                person: person.to_string(),
                value,
                at: Instant::now(),
            },
        );
        id
    }

    /// Take the value held under `id`, only for the tenant and person it was
    /// held for; it is held no longer either way.
    pub fn take(&self, id: Uuid, tenant: &TenantId, person: &str) -> Option<SensitiveString> {
        let held = self.held().remove(&id)?;
        (held.tenant == *tenant && held.person == person).then_some(held.value)
    }

    /// Drop the value held under `id`, if any.
    pub fn discard_hold(&self, id: Uuid) {
        self.held().remove(&id);
    }

    /// How many values are held now.
    pub fn held_count(&self) -> usize {
        self.held().len()
    }

    /// Write `value` as `field` of `path` in `tenant`'s `store`, keeping the
    /// secret's other fields.
    pub async fn write(
        &self,
        tenant: &TenantId,
        store: SecretStoreKind,
        path: &str,
        field: &str,
        value: SensitiveString,
    ) -> Result<(), String> {
        if !valid_field(field) {
            return Err(format!(
                "field {field:?} must be letters, digits, '-' or '_'"
            ));
        }
        let at = store.location(tenant, path)?;
        let mut fields = self.fields_of(&at, store, path).await?.unwrap_or_default();
        fields.insert(field.to_string(), value);
        self.secrets
            .write_secret(
                &at.effective_mount(),
                &at.path,
                fields,
                &AccessContext::system(ACCESS),
            )
            .await
            .map_err(|_| format!("{} could not be written", store.shown(path)))
    }

    /// Remove `field` of `path`, or the whole secret when no field is named.
    /// Answers whether there was anything to remove.
    pub async fn delete(
        &self,
        tenant: &TenantId,
        store: SecretStoreKind,
        path: &str,
        field: Option<&str>,
    ) -> Result<bool, String> {
        let at = store.location(tenant, path)?;
        let Some(mut fields) = self.fields_of(&at, store, path).await? else {
            return Ok(false);
        };
        let context = AccessContext::system(ACCESS);
        let unwritable = || format!("{} could not be changed", store.shown(path));
        match field {
            Some(field) => {
                if fields.remove(field).is_none() {
                    return Ok(false);
                }
                if fields.is_empty() {
                    self.secrets
                        .delete_secret(&at.effective_mount(), &at.path, &context)
                        .await
                        .map_err(|_| unwritable())?;
                } else {
                    self.secrets
                        .write_secret(&at.effective_mount(), &at.path, fields, &context)
                        .await
                        .map_err(|_| unwritable())?;
                }
            }
            None => self
                .secrets
                .delete_secret(&at.effective_mount(), &at.path, &context)
                .await
                .map_err(|_| unwritable())?,
        }
        Ok(true)
    }

    /// The secrets one level under `path` (the store's top when empty), and
    /// the field names of the secret at `path` when there is one: names
    /// only, never a value.
    pub async fn list(
        &self,
        tenant: &TenantId,
        store: SecretStoreKind,
        path: &str,
    ) -> Result<Value, String> {
        // The store's own top: the location of a one-letter path, less it.
        let top = store.location(tenant, "x")?;
        let root = top.path.trim_end_matches('x').to_string();
        let (at, fields) = if path.is_empty() {
            (top, None)
        } else {
            let at = store.location(tenant, path)?;
            let fields = self
                .fields_of(&at, store, path)
                .await?
                .map(|f| f.into_keys().collect::<Vec<_>>());
            (at, fields)
        };
        let prefix = if path.is_empty() {
            root.clone()
        } else {
            format!("{}/", at.path)
        };
        let entries: Vec<String> = self
            .secrets
            .list_secrets(
                &at.effective_mount(),
                &prefix,
                &AccessContext::system(ACCESS),
            )
            .await
            .map_err(|_| format!("{} could not be listed", store.shown(path)))?
            .into_iter()
            .filter_map(|p| p.strip_prefix(root.as_str()).map(str::to_string))
            .filter(|p| !p.is_empty())
            .collect();
        Ok(json!({
            "store": store.as_str(),
            "path": path,
            "entries": entries,
            "fields": fields,
        }))
    }

    /// The fields of the secret at `at`, none when there is no secret; read
    /// here only to keep them on a write, never answered.
    async fn fields_of(
        &self,
        at: &SecretPath,
        store: SecretStoreKind,
        path: &str,
    ) -> Result<Option<HashMap<String, SensitiveString>>, String> {
        match self
            .secrets
            .read_secret(
                &at.effective_mount(),
                &at.path,
                &AccessContext::system(ACCESS),
            )
            .await
        {
            Ok(fields) => Ok(Some(fields)),
            Err(SecretsError::SecretNotFound { .. }) => Ok(None),
            Err(_) => Err(format!("{} could not be read", store.shown(path))),
        }
    }
}

impl HeldValues for SecretWriteService {
    /// A write settled without running: its value is dropped.
    fn discard(&self, request: &ToolApprovalRequest) {
        if let Some(id) = request
            .arguments
            .get(VALUE_HOLD_ARGUMENT)
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
        {
            self.discard_hold(id);
        }
    }
}
