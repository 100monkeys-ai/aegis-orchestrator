// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The secret tools: `aegis.secret.write`, `aegis.secret.list` and
//! `aegis.secret.delete`, over the calling tenant's workspace and host-state
//! secret stores, the stores the `/v1/workspace-secrets` and
//! `/v1/host-state-secrets` routes write. A value is never read back.
//!
//! A write's value is taken out of the call's arguments as the call arrives,
//! before anything records them, and staged in the tenant's vault under a
//! hold id (`SecretWriteService`), so any node can complete the answer; the
//! call goes on carrying the hold's id and the value's length, a short one
//! only as "fewer than 16 bytes", and never a digest of the value. Zaru Web
//! sends the value encrypted to the workspace's key (`sealed_value`), which
//! is opened here, at the same point; for such a write the call also carries
//! the SHA-256 of the encrypted form, which the page shows beside the form
//! (`sealed_sha256`, DEC-164 clause 7).
//!
//! A write or a delete runs only on its person's answer to
//! its approval request, or their standing allow for it, from the stored
//! request: reached any other way it changes nothing. In a team's
//! workspace that answer must be an active Owner's or Admin's of the team:
//! a Member's own answer to their card, or their own standing allow,
//! changes nothing, as the `/v1/workspace-secrets` route refuses them.

use super::*;
use crate::application::refusal_cause::{invalid, refused, RefusalCause};
use crate::application::secret_write_service::{
    fingerprint, valid_field, SecretStoreKind, SecretWriteService, MAX_SECRET_VALUE_BYTES,
    SEALED_VALUE_ARGUMENT, SECRET_ROLE_REFUSED, VALUE_HOLD_ARGUMENT,
};
use crate::domain::iam::TenantScope;
use crate::domain::secrets::SensitiveString;
use crate::domain::tool_approval::ToolApprovalRequest;
use serde_json::json;

pub(super) const SECRET_WRITE_TOOL: &str = "aegis.secret.write";
pub(super) const SECRET_LIST_TOOL: &str = "aegis.secret.list";
pub(super) const SECRET_DELETE_TOOL: &str = "aegis.secret.delete";

pub(super) const SECRET_TOOLS: [&str; 3] =
    [SECRET_WRITE_TOOL, SECRET_LIST_TOOL, SECRET_DELETE_TOOL];

/// The tools that change a secret, each only on its person's answer.
pub(super) fn changes_a_secret(tool_name: &str) -> bool {
    tool_name == SECRET_WRITE_TOOL || tool_name == SECRET_DELETE_TOOL
}

/// The SHA-256 of a write's encrypted value: what a person compares between
/// the page and the card. It says nothing of the value.
const SEALED_CODE_ARGUMENT: &str = "sealed_sha256";

/// The shortest value whose exact length its card tells.
const TOLD_LENGTH_BYTES: usize = 16;

/// A value's length as its card tells it: exact from [`TOLD_LENGTH_BYTES`].
fn told_length(length: usize) -> Value {
    if length < TOLD_LENGTH_BYTES {
        json!(format!("fewer than {TOLD_LENGTH_BYTES} bytes"))
    } else {
        json!(length)
    }
}

const NO_SECRETS: &str = "Secret tools are not available on this node.";

fn arg_str<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str)
}

fn store_of(args: &Value) -> Result<SecretStoreKind, String> {
    SecretStoreKind::parse(arg_str(args, "store").ok_or("`store` is required.")?)
}

fn path_of(args: &Value) -> Result<&str, String> {
    arg_str(args, "path")
        .filter(|p| !p.is_empty())
        .ok_or_else(|| "`path` is required.".to_string())
}

impl ToolInvocationService {
    /// The secret tools' store, with the values of writes waiting for their
    /// person.
    pub fn with_secret_writes(mut self, service: Arc<SecretWriteService>) -> Self {
        self.secret_writes = Some(service);
        self
    }

    /// Take a write's value out of its arguments as the call arrives, before
    /// anything records them: hold it, and leave its length as
    /// [`told_length`] tells it, the code of its encrypted form if it came
    /// encrypted, and the hold's id in its place. A malformed write is
    /// refused before anything is held; any other tool is unchanged.
    pub(super) async fn hold_secret_value(
        &self,
        tool_name: &str,
        args: &mut Value,
        tenant: &TenantId,
        person: Option<&str>,
    ) -> Result<Option<uuid::Uuid>, SealSessionError> {
        if tool_name != SECRET_WRITE_TOOL {
            return Ok(None);
        }
        let refused = SealSessionError::InvalidArguments;
        let Some(map) = args.as_object_mut() else {
            return Err(refused("the arguments must be an object".to_string()));
        };
        // A value taken out of the call goes with it whatever else is wrong.
        let value = map.remove("value");
        let sealed = map.remove(SEALED_VALUE_ARGUMENT);
        // What the card says of the value is never the caller's to write.
        for named in ["length", "sha256", SEALED_CODE_ARGUMENT] {
            map.remove(named);
        }
        let sealed_code = sealed
            .as_ref()
            .and_then(|sealed| arg_str(sealed, "ciphertext"))
            .map(fingerprint);
        let service = self
            .secret_writes
            .as_ref()
            .ok_or_else(|| refused(NO_SECRETS.to_string()))?;
        if map.contains_key(VALUE_HOLD_ARGUMENT) {
            return Err(refused(format!(
                "`{VALUE_HOLD_ARGUMENT}` is not an argument a caller gives"
            )));
        }
        let person = person
            .filter(|p| !p.is_empty())
            .ok_or_else(|| refused(format!("{SECRET_WRITE_TOOL} needs a person to approve it")))?;
        let as_value = Value::Object(map.clone());
        let store = store_of(&as_value).map_err(refused)?;
        let path = path_of(&as_value).map_err(refused)?;
        store.location(tenant, path).map_err(refused)?;
        let field = arg_str(&as_value, "field").unwrap_or_default();
        if !valid_field(field) {
            return Err(refused(format!(
                "`field` {field:?} must be letters, digits, '-' or '_'"
            )));
        }
        let value = match (value, sealed) {
            (Some(_), Some(_)) => {
                return Err(refused(format!(
                    "give `value` or `{SEALED_VALUE_ARGUMENT}`, not both"
                )))
            }
            (None, Some(sealed)) => Some(
                service
                    .open_submission(tenant, &sealed, store, path, field)
                    .await
                    .map_err(refused)?,
            ),
            (Some(Value::String(v)), None) => Some(SensitiveString::new(v)),
            _ => None,
        };
        let value = match value {
            Some(v) if !v.is_empty() => v,
            _ => {
                return Err(refused(
                    "`value` is required: a non-empty string".to_string(),
                ))
            }
        };
        let length = value.expose().len();
        if length > MAX_SECRET_VALUE_BYTES {
            return Err(refused(format!(
                "`value` is {length} bytes; a secret holds at most {MAX_SECRET_VALUE_BYTES}"
            )));
        }
        map.insert("length".to_string(), told_length(length));
        if let Some(code) = sealed_code {
            map.insert(SEALED_CODE_ARGUMENT.to_string(), json!(code));
        }
        let hold = service
            .hold(tenant, person, value)
            .await
            .map_err(SealSessionError::InvalidArguments)?;
        map.insert(VALUE_HOLD_ARGUMENT.to_string(), json!(hold.to_string()));
        Ok(Some(hold))
    }

    /// Drop a held value unless its call was stored pending its person's
    /// answer: a refused, failed or otherwise answered write keeps nothing.
    pub(super) async fn settle_secret_hold<E>(
        &self,
        tenant: &TenantId,
        hold: Option<uuid::Uuid>,
        outcome: &std::result::Result<ToolInvocationResult, E>,
    ) {
        let (Some(hold), Some(service)) = (hold, self.secret_writes.as_ref()) else {
            return;
        };
        let pending = match outcome {
            Ok(ToolInvocationResult::Direct(v)) => {
                v.get("status").and_then(Value::as_str) == Some("approval_pending")
            }
            _ => false,
        };
        if !pending {
            service.discard_hold(tenant, hold).await;
        }
    }

    /// Drop a held value whose call went no further.
    pub(super) async fn discard_secret_hold(&self, tenant: &TenantId, hold: Option<uuid::Uuid>) {
        if let (Some(hold), Some(service)) = (hold, self.secret_writes.as_ref()) {
            service.discard_hold(tenant, hold).await;
        }
    }

    /// One secret tool past the gate. A list answers names; a write or a
    /// delete reached here has no answer of its person's and changes nothing.
    pub(super) async fn invoke_aegis_secret_tool(
        &self,
        tool_name: &str,
        args: &Value,
        scope: &TenantScope,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let tenant = &scope.authenticated_tenant;
        let answer = match (tool_name, self.secret_writes.as_ref()) {
            (_, None) => Err(NO_SECRETS.to_string()),
            (SECRET_LIST_TOOL, Some(service)) => {
                let path = arg_str(args, "path").unwrap_or_default();
                // An empty path is the store's top, which every other one is under.
                let place = if path.is_empty() { "x" } else { path };
                let asked = store_of(args).and_then(|store| {
                    store.location(tenant, place)?;
                    Ok(store)
                });
                match asked {
                    Ok(store) => service.list(tenant, store, path).await,
                    Err(sentence) => Err(invalid(sentence)),
                }
            }
            (_, Some(_)) => Err(refused(
                RefusalCause::Forbidden,
                format!(
                    "{tool_name} runs only on its person's answer to its approval request; nothing was changed"
                ),
            )),
        };
        Ok(ToolInvocationResult::Direct(match answer {
            Ok(body) => body,
            Err(sentence) => json!({ "tool": tool_name, "error": sentence }),
        }))
    }

    /// A secret's write or delete, run on its person's answer to its stored
    /// request: as that person, in the request's tenant, the write with the
    /// value held for it. None for any other stored call.
    pub(super) async fn secret_call_on_approval(
        &self,
        request: &ToolApprovalRequest,
    ) -> Option<std::result::Result<Value, String>> {
        if !changes_a_secret(&request.tool_name) {
            return None;
        }
        let Some(service) = self.secret_writes.as_ref() else {
            return Some(Err(NO_SECRETS.to_string()));
        };
        Some(self.run_secret_call(service, request).await)
    }

    async fn run_secret_call(
        &self,
        service: &SecretWriteService,
        request: &ToolApprovalRequest,
    ) -> std::result::Result<Value, String> {
        let args = &request.arguments;
        let tenant = &request.tenant_id;
        // In a team's workspace only an active Owner's or Admin's answer
        // changes a secret (AEGIS ADR-166 R4; aegis-architecture ITEM-206):
        // the person who answered the card, else, for a call their standing
        // allow let through, its own person. A refused write's held value is
        // dropped with it.
        let answered_by = request
            .decided_by
            .as_deref()
            .filter(|p| !p.is_empty())
            .unwrap_or(&request.user_sub);
        if let Err(refusal) = service.may_change(tenant, answered_by).await {
            if let Some(hold) =
                arg_str(args, VALUE_HOLD_ARGUMENT).and_then(|id| uuid::Uuid::parse_str(id).ok())
            {
                service.discard_hold(tenant, hold).await;
            }
            let cause = if refusal == SECRET_ROLE_REFUSED {
                RefusalCause::Forbidden
            } else {
                RefusalCause::Unavailable
            };
            return Err(refused(cause, refusal));
        }
        let store = store_of(args).map_err(invalid)?;
        let path = path_of(args).map_err(invalid)?;
        store.location(tenant, path).map_err(invalid)?;
        if request.tool_name == SECRET_DELETE_TOOL {
            let field = arg_str(args, "field").filter(|f| !f.is_empty());
            let deleted = service.delete(tenant, store, path, field).await?;
            return Ok(json!({
                "deleted": deleted,
                "store": store.as_str(),
                "path": store.shown(path),
                "field": field,
            }));
        }
        let field = arg_str(args, "field").unwrap_or_default();
        let held = match arg_str(args, VALUE_HOLD_ARGUMENT)
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
        {
            Some(id) => service.take(id, tenant, &request.user_sub).await,
            None => None,
        };
        let value = held.ok_or_else(|| {
            "the value of this write is no longer held (it outlived its request, or was \
             already settled); nothing was written: send the write again"
                .to_string()
        })?;
        service.write(tenant, store, path, field, value).await?;
        Ok(json!({
            "written": true,
            "store": store.as_str(),
            "path": store.shown(path),
            "field": field,
        }))
    }
}
