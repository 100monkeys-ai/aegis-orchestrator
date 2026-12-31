// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A person's secrets, written by an agent on the person's answer to each
//! write: the `aegis.secret.*` tools' store, over the same two stores the
//! `/v1/workspace-secrets` and `/v1/host-state-secrets` routes write.
//!
//! A write's value never travels with its approval request. When the call
//! arrives it is taken out of the arguments and staged in the tenant's own
//! vault, at a staging path keyed by a random hold id
//! (`pending-secret-writes/<hold>`, under `users/<u->/` for a person's
//! tenant), outside every path the secret stores list or read. The stored
//! request names the hold, the value's length and, for a value that came
//! encrypted, the SHA-256 of that form, never of the value.
//!
//! Whichever node takes the person's answer completes it: the
//! value is written on approval, and its staging entry is deleted on every
//! terminal outcome (written, denied, refused by a standing deny, expired).
//! A staged value orphaned past the request's time to wait is swept.
//! Secret values live only in the vault, never in Postgres, sealed or not.
//! Nothing here logs, returns or stores a value anywhere but the vault.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::application::tool_approval_service::HeldValues;
use crate::application::workload_identity_service::TeamManagers;
use crate::domain::secrets::{
    AccessContext, SecretPath, SecretStore, SecretsError, SensitiveBytes, SensitiveString,
};
use crate::domain::shared_kernel::TenantId;
use crate::domain::tool_approval::{ToolApprovalRequest, PENDING_APPROVAL_TTL_HOURS};
use crate::infrastructure::secret_submission::{self, KeyPair, Sealed};
use crate::infrastructure::secrets_manager::SecretsManager;

/// The argument that carries a write's value encrypted to its workspace's
/// key, in place of `value`: `{key_id, enc, ciphertext}`.
pub const SEALED_VALUE_ARGUMENT: &str = "sealed_value";

/// The refusal of an encrypted value that does not open.
pub const SEALED_VALUE_UNREADABLE: &str = "The encrypted value could not be read, so nothing was saved. Reload the page and save it again.";

/// Why no encrypted value can be opened or made: the vault's fault, not the caller's.
pub const NO_SUBMISSION_KEY: &str =
    "The workspace's key for encrypted values could not be read; nothing was saved.";

/// The argument a stored write names its held value by.
pub const VALUE_HOLD_ARGUMENT: &str = "value_hold";

/// The largest value a write takes, in bytes.
pub const MAX_SECRET_VALUE_BYTES: usize = 64 * 1024;

const ACCESS: &str = "aegis-secret-tools";

/// The refusal of a team secret's write or delete that no active Owner or
/// Admin of the team answered, the code and sentence the
/// `/v1/workspace-secrets` route refuses a Member with.
pub const SECRET_ROLE_REFUSED: &str = "workspace_secret_role: Only the team's owner or an admin can write or delete a team secret; nothing was changed.";

/// The refusal of a team secret's write or delete when the answering
/// person's role in the team cannot be read: it fails closed.
pub const SECRET_ROLE_UNREADABLE: &str = "membership_unavailable: Your role in this team could not be read, so the secret was not changed.";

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

/// A text's SHA-256, as lowercase hex. A write's card carries it of the
/// encrypted form of a value, never of the value.
pub fn fingerprint(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn base64_of(bytes: &SensitiveBytes) -> SensitiveString {
    SensitiveString::new(base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        bytes.expose(),
    ))
}

/// The staging area under a tenant's vault, where a write's value waits for
/// its person's answer: outside `secrets/` and `host-states/`, so neither
/// store lists or reads it.
const STAGING: &str = "pending-secret-writes";

/// The staging area of `tenant`, its path ending in `/`.
pub fn staging_root(tenant: &TenantId) -> SecretPath {
    let inner = if tenant.as_str().starts_with("u-") {
        format!("users/{}/{STAGING}/", tenant.as_str())
    } else {
        format!("{STAGING}/")
    };
    SecretPath::for_tenant(tenant.clone(), "kv", inner)
}

/// Where the value held under `id` is staged in `tenant`'s vault.
pub fn staging_path(tenant: &TenantId, id: Uuid) -> SecretPath {
    let root = staging_root(tenant);
    SecretPath::for_tenant(tenant.clone(), "kv", format!("{}{id}", root.path()))
}

/// Where a workspace keeps the key its secrets' new values are encrypted to:
/// in its own vault, outside `secrets/` and `host-states/`, so neither store
/// lists or reads it, and every node reads the same one.
pub(crate) fn submission_key_path(tenant: &TenantId) -> SecretPath {
    SecretPath::for_tenant(tenant.clone(), "kv", "secret-submission-key")
}

const KEY_PUBLIC: &str = "public_key";
const KEY_PRIVATE: &str = "private_key";

/// The key a workspace's secrets are encrypted to, as a browser reads it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SubmissionKey {
    pub key_id: String,
    /// An uncompressed P-256 point, in base64.
    pub public_key: String,
}

/// What an encrypted value is bound to: the store, path and field it is
/// written at. None of them can hold a line end.
pub fn submission_aad(store: SecretStoreKind, path: &str, field: &str) -> Vec<u8> {
    format!("{}\n{path}\n{field}", store.as_str()).into_bytes()
}

const STAGED_VALUE: &str = "value";
const STAGED_PERSON: &str = "person";
const STAGED_AT: &str = "held_at";

/// The tenant's secrets for the `aegis.secret.*` tools, and the values of
/// writes waiting for their person, staged in the tenant's vault.
pub struct SecretWriteService {
    secrets: Arc<SecretsManager>,
    hold_for: chrono::Duration,
    /// Who manages each team: the only people whose answer changes a
    /// team's secret. Unset, a team's secret changes on no one's answer.
    team_managers: Option<Arc<dyn TeamManagers>>,
}

impl SecretWriteService {
    pub fn new(secrets: Arc<SecretsManager>) -> Self {
        Self {
            secrets,
            hold_for: chrono::Duration::hours(PENDING_APPROVAL_TTL_HOURS),
            team_managers: None,
        }
    }

    /// Who manages each team (its active owners and admins), read when a
    /// team's secret is to change.
    pub fn with_team_managers(mut self, managers: Arc<dyn TeamManagers>) -> Self {
        self.team_managers = Some(managers);
        self
    }

    /// Whether `person`'s answer may change a secret of `tenant`. In a
    /// person's own workspace it may, as before. In a team's, only an active
    /// Owner or Admin of the team may write or delete its secrets, as the
    /// `/v1/workspace-secrets` route admits: a Member's own answer changes
    /// nothing. Fails closed when the role cannot be read.
    pub async fn may_change(&self, tenant: &TenantId, person: &str) -> Result<(), String> {
        if !tenant.is_team() {
            return Ok(());
        }
        if person.is_empty() {
            return Err(SECRET_ROLE_REFUSED.to_string());
        }
        let Some(managers) = self.team_managers.as_ref() else {
            return Err(SECRET_ROLE_UNREADABLE.to_string());
        };
        match managers.manages(tenant, person).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(SECRET_ROLE_REFUSED.to_string()),
            Err(_) => Err(SECRET_ROLE_UNREADABLE.to_string()),
        }
    }

    /// The vault itself, past the read cache: a staged value is never
    /// cached on a node.
    fn vault(&self) -> Arc<dyn SecretStore> {
        self.secrets.secret_store()
    }

    /// The key `tenant`'s values are encrypted to, made on its first use.
    pub async fn submission_key(&self, tenant: &TenantId) -> Result<SubmissionKey, String> {
        let unreadable = || NO_SUBMISSION_KEY.to_string();
        let pair = match self.submission_pair(tenant).await? {
            Some(pair) => pair,
            None => {
                let made = secret_submission::generate().map_err(|_| unreadable())?;
                let at = submission_key_path(tenant);
                let private = base64_of(&made.private_key);
                self.vault()
                    .write(
                        &at.effective_mount(),
                        at.path(),
                        HashMap::from([
                            (
                                KEY_PUBLIC.to_string(),
                                SensitiveString::new(made.public_key),
                            ),
                            (KEY_PRIVATE.to_string(), private),
                        ]),
                    )
                    .await
                    .map_err(|_| unreadable())?;
                // Read back: two nodes may have made one at once, and the
                // last written is the workspace's. A value encrypted to the
                // other is refused, and saved again with this one.
                self.submission_pair(tenant).await?.ok_or_else(unreadable)?
            }
        };
        Ok(SubmissionKey {
            key_id: secret_submission::key_id(&pair.public_key),
            public_key: pair.public_key,
        })
    }

    /// `tenant`'s key pair, read from its vault each time: a node keeps none.
    async fn submission_pair(&self, tenant: &TenantId) -> Result<Option<KeyPair>, String> {
        let unreadable = || NO_SUBMISSION_KEY.to_string();
        let at = submission_key_path(tenant);
        let mut stored = match self.vault().read(&at.effective_mount(), at.path()).await {
            Ok(stored) => stored,
            Err(SecretsError::SecretNotFound { .. }) => return Ok(None),
            Err(_) => return Err(unreadable()),
        };
        let public = stored.remove(KEY_PUBLIC).ok_or_else(unreadable)?;
        let private = stored.remove(KEY_PRIVATE).ok_or_else(unreadable)?;
        let private =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, private.expose())
                .map_err(|_| unreadable())?;
        Ok(Some(KeyPair {
            public_key: public.expose_owned(),
            private_key: SensitiveBytes::new(private),
        }))
    }

    /// The value of a write whose caller encrypted it to `tenant`'s key.
    /// One that was changed on its way, was bound to another store, path or
    /// field, or was encrypted to another key is refused.
    pub async fn open_submission(
        &self,
        tenant: &TenantId,
        sealed: &Value,
        store: SecretStoreKind,
        path: &str,
        field: &str,
    ) -> Result<SensitiveString, String> {
        let unreadable = || SEALED_VALUE_UNREADABLE.to_string();
        let part = |name: &str| {
            sealed
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(unreadable)
        };
        let key_id = part("key_id")?;
        let sealed = Sealed {
            enc: part("enc")?,
            ciphertext: part("ciphertext")?,
        };
        // The longest value, with HPKE's 16-byte tag, in base64.
        if sealed.ciphertext.len() > (MAX_SECRET_VALUE_BYTES + 16).div_ceil(3) * 4 {
            return Err(format!(
                "`value` is too long; a secret holds at most {MAX_SECRET_VALUE_BYTES} bytes"
            ));
        }
        let pair = self.submission_pair(tenant).await?.ok_or_else(unreadable)?;
        if secret_submission::key_id(&pair.public_key) != key_id {
            return Err(unreadable());
        }
        let aad = submission_aad(store, path, field);
        secret_submission::open(&pair.private_key, &aad, &sealed).map_err(|_| unreadable())
    }

    /// Stage `value` for `person`'s write in `tenant`, answering its hold
    /// id. Values of `tenant`'s staged past their time are swept first.
    pub async fn hold(
        &self,
        tenant: &TenantId,
        person: &str,
        value: SensitiveString,
    ) -> Result<Uuid, String> {
        self.sweep(tenant, Utc::now()).await;
        let id = Uuid::new_v4();
        let at = staging_path(tenant, id);
        let staged = HashMap::from([
            (STAGED_VALUE.to_string(), value),
            (STAGED_PERSON.to_string(), SensitiveString::new(person)),
            (
                STAGED_AT.to_string(),
                SensitiveString::new(Utc::now().to_rfc3339()),
            ),
        ]);
        self.vault()
            .write(&at.effective_mount(), at.path(), staged)
            .await
            .map_err(|_| "the value could not be held for its person's answer".to_string())?;
        Ok(id)
    }

    /// Take the value staged under `id` in `tenant`, only for the person it
    /// was held for; it is staged no longer either way.
    pub async fn take(&self, id: Uuid, tenant: &TenantId, person: &str) -> Option<SensitiveString> {
        let at = staging_path(tenant, id);
        let mut staged = self
            .vault()
            .read(&at.effective_mount(), at.path())
            .await
            .ok()?;
        self.discard_hold(tenant, id).await;
        let held_for = staged.get(STAGED_PERSON).map(|p| p.expose().to_string());
        (held_for.as_deref() == Some(person))
            .then(|| staged.remove(STAGED_VALUE))
            .flatten()
    }

    /// Delete the value staged under `id` in `tenant`, if any.
    pub async fn discard_hold(&self, tenant: &TenantId, id: Uuid) {
        let at = staging_path(tenant, id);
        match self.vault().delete(&at.effective_mount(), at.path()).await {
            Ok(()) | Err(SecretsError::SecretNotFound { .. }) => {}
            Err(e) => tracing::warn!(
                tenant = %tenant.as_str(),
                hold = %id,
                error = %e,
                "A staged secret value could not be deleted; the sweep retries it"
            ),
        }
    }

    /// The hold ids staged in `tenant` now.
    async fn staged_ids(&self, tenant: &TenantId) -> Vec<Uuid> {
        let root = staging_root(tenant);
        self.vault()
            .list(&root.effective_mount(), root.path())
            .await
            .unwrap_or_default()
            .iter()
            .filter_map(|p| {
                let name = p.strip_prefix(root.path()).unwrap_or(p);
                Uuid::parse_str(name.trim_end_matches('/')).ok()
            })
            .collect()
    }

    /// How many values are staged in `tenant` now.
    pub async fn held_count(&self, tenant: &TenantId) -> usize {
        self.staged_ids(tenant).await.len()
    }

    /// Delete every value staged in `tenant` longer than a request waits,
    /// as of `now`, and any staged entry whose time cannot be read: an
    /// orphan, its request settled without its deletion, or never stored.
    /// Answers how many were deleted.
    pub async fn sweep(&self, tenant: &TenantId, now: DateTime<Utc>) -> usize {
        let mut swept = 0;
        for id in self.staged_ids(tenant).await {
            let at = staging_path(tenant, id);
            let held_at = match self.vault().read(&at.effective_mount(), at.path()).await {
                Ok(staged) => staged
                    .get(STAGED_AT)
                    .and_then(|t| DateTime::parse_from_rfc3339(t.expose()).ok())
                    .map(|t| t.with_timezone(&Utc)),
                Err(SecretsError::SecretNotFound { .. }) => continue,
                Err(_) => continue,
            };
            if held_at.is_none_or(|t| now - t >= self.hold_for) {
                self.discard_hold(tenant, id).await;
                swept += 1;
            }
        }
        swept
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
                at.path(),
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
                        .delete_secret(&at.effective_mount(), at.path(), &context)
                        .await
                        .map_err(|_| unwritable())?;
                } else {
                    self.secrets
                        .write_secret(&at.effective_mount(), at.path(), fields, &context)
                        .await
                        .map_err(|_| unwritable())?;
                }
            }
            None => self
                .secrets
                .delete_secret(&at.effective_mount(), at.path(), &context)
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
        let root = top.path().trim_end_matches('x').to_string();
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
            format!("{}/", at.path())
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
                at.path(),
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

#[async_trait]
impl HeldValues for SecretWriteService {
    /// A write settled without running: its staged value is deleted.
    async fn discard(&self, request: &ToolApprovalRequest) {
        if let Some(id) = request
            .arguments
            .get(VALUE_HOLD_ARGUMENT)
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
        {
            self.discard_hold(&request.tenant_id, id).await;
        }
    }

    /// Orphans staged in `tenant` past their time are deleted.
    async fn sweep(&self, tenant: &TenantId, now: DateTime<Utc>) {
        let swept = SecretWriteService::sweep(self, tenant, now).await;
        if swept > 0 {
            tracing::info!(
                tenant = %tenant.as_str(),
                swept,
                "Deleted staged secret values past their time"
            );
        }
    }
}
