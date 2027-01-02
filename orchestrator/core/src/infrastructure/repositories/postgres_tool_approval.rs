// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Tool approval repositories (AEGIS ADR-126 D3)
//!
//! [`PostgresToolApprovalRepository`] stores requests and policies in the
//! `tool_approval_requests` and `tool_approval_policies` tables of migration
//! `036_tool_approvals.sql`, with the `conversation_id` column of
//! `044_tool_approval_conversation.sql` and the policies' `effect` of
//! `046_tool_approval_policy_effect.sql` and the `profile_id` columns of
//! `050_profile_scoping.sql` and the requests' `contexts` of
//! `053_tool_approval_contexts.sql`; [`InMemoryToolApprovalRepository`] keeps them in
//! process, for tests and for a daemon run without a database.
//!
//! ## One standing choice per key (ADR-126, Update of 2026-10-08 (2))
//!
//! [`ToolApprovalRepository::insert_policy`] revokes every unrevoked policy of
//! the same tenant, user, tool, binding and profile (AEGIS ADR-140 D9) and
//! inserts the new one in one
//! transaction, holding a transaction-scoped advisory lock on that key, so
//! two writers of one key run one after the other and an allow and a deny
//! never coexist.
//!
//! ## Sealing (ADR-126, Updates of 2026-10-04 clause 2 and 2026-10-08)
//!
//! A request's `arguments`, `summary`, `result` and `error` are stored as
//! OpenBao Transit ciphertext under the tenant's key ([`transit_key`]), and the
//! row says so in `sealed` (migration `045_tool_approval_sealed.sql`): the
//! ciphertext is a JSON string in the JSONB columns `arguments` and `result`
//! and the text itself in the TEXT columns `summary` and `error`. A row
//! written before the migration has `sealed = false` and is read as stored.
//! A request's `contexts` (ADR-126, Update of 2026-10-14) is sealed with
//! `arguments`, a JSON string in its JSONB column, and opened with it.
//!
//! The reads that answer the request's own user or run its stored call
//! ([`ToolApprovalRepository::find_request`],
//! [`ToolApprovalRepository::find_request_for_user`],
//! [`ToolApprovalRepository::list_requests_for_user`],
//! [`ToolApprovalRepository::decide_pending`],
//! [`ToolApprovalRepository::take_lost_run`]) unseal; the person's list
//! opens only what it shows ([`RequestFields::Listed`]); the operator's list
//! ([`ToolApprovalRepository::list_requests`]) and the expiry sweep
//! ([`ToolApprovalRepository::expire_pending_before`]) answer the sealed fields
//! still sealed and decrypt nothing. A refused seal stores nothing, and a
//! refused unseal fails the read.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::postgres::{PgPool, PgRow};
use sqlx::Row;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::domain::agent::AgentId;
use crate::domain::execution::ExecutionId;
use crate::domain::repository::RepositoryError;
use crate::domain::tenant::TenantId;
use crate::domain::tool_approval::{
    LostRun, RequestFields, RequestPage, ToolApprovalId, ToolApprovalPolicy,
    ToolApprovalPolicyEffect, ToolApprovalPolicyId, ToolApprovalRepository, ToolApprovalRequest,
    ToolApprovalStatus, RUN_LEASE_SECONDS, STATE_APPLY_TOOLS,
};
use crate::infrastructure::secrets_manager::SecretsManager;

const REQUEST_COLUMNS: &str = "id, tenant_id, user_sub, execution_id, agent_id, tool_name, \
     arguments, summary, binding_id, security_context_name, policy_id, status, created_at, \
     decided_at, decided_by, result, error, conversation_id, schedule_id, profile_id, contexts, \
     workload_initiator, sealed, profile_bounds, admitted_by, precondition, key_scopes";

/// Whose a request is: `$1` the tenant, `$2` the person
/// ([`ToolApprovalRequest::belongs_to`]). The person's list and their read
/// of one request by its id both select by it, so the two never drift.
const OWNED_BY_USER: &str = "tenant_id = $1 AND user_sub = $2";

/// What a read answers: the stored columns and the name of the schedule
/// whose run made the call (AEGIS ADR-139 N9). A deleted schedule keeps its
/// row, so its name is still answered.
const READ_COLUMNS: &str = "id, tenant_id, user_sub, execution_id, agent_id, tool_name, \
     arguments, summary, binding_id, security_context_name, policy_id, status, created_at, \
     decided_at, decided_by, result, error, conversation_id, schedule_id, profile_id, contexts, \
     workload_initiator, sealed, profile_bounds, admitted_by, precondition, key_scopes, \
     (SELECT s.name FROM schedules s WHERE s.id = tool_approval_requests.schedule_id) \
     AS schedule_name";

const POLICY_COLUMNS: &str =
    "id, tenant_id, user_sub, tool_name, binding_id, effect, created_at, created_by, revoked_at, \
     profile_id";

/// The text a policy's advisory lock is keyed on: its tenant, user, tool,
/// binding (`=<binding>`, or `-` for none) and profile (likewise), separated
/// by a byte none of them holds.
fn policy_lock_key(policy: &ToolApprovalPolicy) -> String {
    let binding = match &policy.binding_id {
        Some(binding) => format!("={binding}"),
        None => "-".to_string(),
    };
    let profile = match &policy.profile_id {
        Some(profile) => format!("={profile}"),
        None => "-".to_string(),
    };
    format!(
        "tool_approval_policy\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{binding}\u{1f}{profile}",
        policy.tenant_id.as_str(),
        policy.user_sub,
        policy.tool_name,
    )
}

/// The Transit key a tenant's approval requests are sealed under.
pub fn transit_key(tenant_id: &TenantId) -> String {
    format!("tool-approvals-{}", tenant_id.as_str())
}

pub struct PostgresToolApprovalRepository {
    pool: PgPool,
    secrets: Arc<SecretsManager>,
}

/// A request as its row holds it, before any unsealing.
struct StoredRequest {
    request: ToolApprovalRequest,
    sealed: bool,
}

impl PostgresToolApprovalRepository {
    pub fn new(pool: PgPool, secrets: Arc<SecretsManager>) -> Self {
        Self { pool, secrets }
    }

    /// Every policy whose tool names a former server name, its tool
    /// rewritten to the server's own name (Carbon Forge ADR-0198, Update of
    /// 2026-10-21, R3 step 6; the rule is
    /// [`former_names_migration::tool_name`](super::former_names_migration::tool_name)).
    ///
    /// One standing choice per key (this module's header): the gate reads a
    /// tool by its server's own name first and by a former name only when
    /// that finds none. So an unrevoked policy under a former name whose key
    /// already has an unrevoked policy under the server's own name is left as
    /// it was and logged: rewritten, it would stand beside that one, and the
    /// newer of the two would be answered instead of the one the gate reads
    /// today. Revoked policies are rewritten freely. A row is written only
    /// while it still names a former name, so a second run rewrites nothing.
    pub async fn rewrite_former_names_in_policies(
        &self,
        former: &crate::domain::node_config::FormerNames,
    ) -> Result<super::former_names_migration::TableRewrite, RepositoryError> {
        let rows = sqlx::query(
            "SELECT id, tool_name FROM tool_approval_policies \
             WHERE split_part(tool_name, '.', 1) = ANY($1)",
        )
        .bind(former.formers())
        .fetch_all(&self.pool)
        .await?;
        let mut done = super::former_names_migration::TableRewrite::default();
        for row in rows {
            let id: Uuid = column(&row, "id")?;
            let stored: String = column(&row, "tool_name")?;
            let Some(tool_name) = super::former_names_migration::tool_name(former, &stored) else {
                continue;
            };
            let written = sqlx::query(
                "UPDATE tool_approval_policies AS p SET tool_name = $2 \
                 WHERE p.id = $1 AND p.tool_name = $3 \
                 AND NOT (p.revoked_at IS NULL AND EXISTS \
                   (SELECT 1 FROM tool_approval_policies AS o \
                    WHERE o.tenant_id = p.tenant_id AND o.user_sub = p.user_sub \
                    AND o.tool_name = $2 AND o.binding_id IS NOT DISTINCT FROM p.binding_id \
                    AND o.profile_id IS NOT DISTINCT FROM p.profile_id \
                    AND o.revoked_at IS NULL))",
            )
            .bind(id)
            .bind(&tool_name)
            .bind(&stored)
            .execute(&self.pool)
            .await?;
            if written.rows_affected() == 0 {
                tracing::warn!(
                    table = "tool_approval_policies",
                    id = %id,
                    reason = %format!(
                        "an unrevoked policy for '{tool_name}' with the same binding and profile \
                         already stands, or the row changed since it was read"
                    ),
                    "A stored former server name was left as it was"
                );
                done.left += 1;
            }
            done.rewritten += written.rows_affected();
        }
        Ok(done)
    }

    /// Every open (`pending`) request naming a former server name, in its
    /// tool or as a key of its `contexts`, rewritten to the server's own name
    /// (Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 6; the rules are
    /// [`former_names_migration::tool_name`](super::former_names_migration::tool_name)
    /// and
    /// [`former_names_migration::contexts`](super::former_names_migration::contexts)).
    /// A sealed row's `contexts` is opened under its tenant's Transit key,
    /// rewritten and sealed again. Decided requests are history and stay. A
    /// row whose `contexts` cannot be opened or would be refused by the
    /// readers is left as it was and logged. A row is written only while it
    /// is still pending and holds what was read, so a second run rewrites
    /// nothing.
    pub async fn rewrite_former_names_in_pending_requests(
        &self,
        former: &crate::domain::node_config::FormerNames,
    ) -> Result<super::former_names_migration::TableRewrite, RepositoryError> {
        // A sealed `contexts` cannot be searched, so every pending row with
        // one is opened.
        let rows = sqlx::query(
            "SELECT id, tenant_id, tool_name, contexts, sealed FROM tool_approval_requests \
             WHERE status = 'pending' \
             AND (split_part(tool_name, '.', 1) = ANY($1) OR contexts IS NOT NULL)",
        )
        .bind(former.formers())
        .fetch_all(&self.pool)
        .await?;
        let mut done = super::former_names_migration::TableRewrite::default();
        for row in rows {
            let id: Uuid = column(&row, "id")?;
            let tenant_id = tenant(column(&row, "tenant_id")?)?;
            let stored_tool: String = column(&row, "tool_name")?;
            let stored_contexts: Option<Value> = column(&row, "contexts")?;
            let sealed: bool = column(&row, "sealed")?;
            let left = |reason: String| {
                tracing::warn!(
                    table = "tool_approval_requests",
                    id = %id,
                    reason = %reason,
                    "A stored former server name was left as it was"
                );
            };
            let tool_name = super::former_names_migration::tool_name(former, &stored_tool);
            let mut contexts = stored_contexts.clone();
            if let Some(stored) = &stored_contexts {
                let open = if sealed {
                    match self.unseal_json(&tenant_id, "contexts", stored).await {
                        Ok(open) => open,
                        Err(e) => {
                            left(format!("its contexts could not be opened: {e}"));
                            done.left += 1;
                            continue;
                        }
                    }
                } else {
                    stored.clone()
                };
                match super::former_names_migration::contexts(former, &open) {
                    Ok(Some(rewritten)) => {
                        contexts = Some(if sealed {
                            self.seal_json(&tenant_id, &rewritten).await?
                        } else {
                            rewritten
                        });
                    }
                    Ok(None) => {}
                    Err(reason) => {
                        left(reason);
                        done.left += 1;
                        continue;
                    }
                }
            }
            if tool_name.is_none() && contexts == stored_contexts {
                continue;
            }
            let written = sqlx::query(
                "UPDATE tool_approval_requests SET tool_name = $2, contexts = $3 \
                 WHERE id = $1 AND status = 'pending' AND tool_name = $4 \
                 AND contexts IS NOT DISTINCT FROM $5",
            )
            .bind(id)
            .bind(tool_name.as_deref().unwrap_or(&stored_tool))
            .bind(&contexts)
            .bind(&stored_tool)
            .bind(&stored_contexts)
            .execute(&self.pool)
            .await?;
            done.rewritten += written.rows_affected();
        }
        Ok(done)
    }

    /// Every stored `aegis.secret.write` request that still holds the digest
    /// and the exact length of its value, cleared of both in its arguments,
    /// its summary and its result (DEC-164 clause 7). Only a write stored by
    /// an earlier version names a `sha256`.
    ///
    /// A sealed row is opened under its tenant's Transit key and sealed
    /// again. One that cannot be opened is left as it was and logged. A row
    /// is written only while it holds what was read. It is marked
    /// (`value_digest_cleared_at`, migration 201) and not opened again once
    /// it is four days old: by then no request waits any longer
    /// (`PENDING_APPROVAL_TTL_HOURS`), so no node of an earlier version
    /// records an answer on it.
    pub async fn clear_secret_value_digests(
        &self,
    ) -> Result<super::former_names_migration::TableRewrite, RepositoryError> {
        let rows = sqlx::query(
            "SELECT id, tenant_id, arguments, summary, result, sealed, \
             created_at < now() - interval '4 days' AS settled \
             FROM tool_approval_requests \
             WHERE tool_name = 'aegis.secret.write' AND value_digest_cleared_at IS NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut done = super::former_names_migration::TableRewrite::default();
        for row in rows {
            let id: Uuid = column(&row, "id")?;
            let tenant_id = tenant(column(&row, "tenant_id")?)?;
            let sealed: bool = column(&row, "sealed")?;
            let settled: bool = column(&row, "settled")?;
            let stored_arguments: Value = column(&row, "arguments")?;
            let stored_summary: String = column(&row, "summary")?;
            let stored_result: Option<Value> = column(&row, "result")?;
            let held = HeldWrite {
                arguments: stored_arguments.clone(),
                summary: stored_summary.clone(),
                result: stored_result.clone(),
            };
            let cleared = match self.cleared_write(&tenant_id, sealed, held).await {
                Ok(cleared) => cleared,
                Err(e) => {
                    tracing::warn!(
                        table = "tool_approval_requests",
                        id = %id,
                        reason = %e,
                        "A stored secret write could not be cleared of its value's digest"
                    );
                    done.left += 1;
                    continue;
                }
            };
            if cleared.is_none() && !settled {
                continue;
            }
            let changed = cleared.is_some();
            let write = cleared.unwrap_or_else(|| HeldWrite {
                arguments: stored_arguments.clone(),
                summary: stored_summary.clone(),
                result: stored_result.clone(),
            });
            let written = sqlx::query(
                "UPDATE tool_approval_requests SET arguments = $2, summary = $3, result = $4, \
                 value_digest_cleared_at = CASE WHEN $5 THEN now() END \
                 WHERE id = $1 AND arguments = $6 AND summary = $7 \
                 AND result IS NOT DISTINCT FROM $8",
            )
            .bind(id)
            .bind(&write.arguments)
            .bind(&write.summary)
            .bind(&write.result)
            .bind(settled)
            .bind(&stored_arguments)
            .bind(&stored_summary)
            .bind(&stored_result)
            .execute(&self.pool)
            .await?;
            if changed {
                done.rewritten += written.rows_affected();
            }
        }
        Ok(done)
    }

    /// A secret write's fields without its value's digest, sealed again if
    /// they were; None when they hold none.
    async fn cleared_write(
        &self,
        tenant_id: &TenantId,
        sealed: bool,
        held: HeldWrite,
    ) -> Result<Option<HeldWrite>, RepositoryError> {
        let open = if sealed {
            let summary = self.unseal(tenant_id, "summary", &held.summary).await?;
            HeldWrite {
                arguments: self
                    .unseal_json(tenant_id, "arguments", &held.arguments)
                    .await?,
                summary: text_of("summary", summary.to_vec())?,
                result: match &held.result {
                    Some(result) => Some(self.unseal_json(tenant_id, "result", result).await?),
                    None => None,
                },
            }
        } else {
            held
        };
        let Some(cleared) = open.without_value_digest() else {
            return Ok(None);
        };
        if !sealed {
            return Ok(Some(cleared));
        }
        Ok(Some(HeldWrite {
            arguments: self.seal_json(tenant_id, &cleared.arguments).await?,
            summary: self.seal(tenant_id, cleared.summary.as_bytes()).await?,
            result: match &cleared.result {
                Some(result) => Some(self.seal_json(tenant_id, result).await?),
                None => None,
            },
        }))
    }

    async fn seal(
        &self,
        tenant_id: &TenantId,
        plaintext: &[u8],
    ) -> Result<String, RepositoryError> {
        self.secrets
            .encrypt(&transit_key(tenant_id), plaintext)
            .await
            .map_err(|e| RepositoryError::Database(format!("seal approval request: {e}")))
    }

    async fn unseal(
        &self,
        tenant_id: &TenantId,
        name: &str,
        ciphertext: &str,
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, RepositoryError> {
        self.secrets
            .decrypt(&transit_key(tenant_id), ciphertext)
            .await
            .map_err(|e| RepositoryError::Database(format!("unseal approval request {name}: {e}")))
    }

    async fn seal_json(
        &self,
        tenant_id: &TenantId,
        value: &Value,
    ) -> Result<Value, RepositoryError> {
        let bytes = serde_json::to_vec(value)
            .map_err(|e| RepositoryError::Serialization(format!("seal approval request: {e}")))?;
        Ok(Value::String(self.seal(tenant_id, &bytes).await?))
    }

    async fn unseal_json(
        &self,
        tenant_id: &TenantId,
        name: &str,
        value: &Value,
    ) -> Result<Value, RepositoryError> {
        let ciphertext = value.as_str().ok_or_else(|| {
            RepositoryError::Serialization(format!("sealed {name} is not a ciphertext string"))
        })?;
        let bytes = self.unseal(tenant_id, name, ciphertext).await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| RepositoryError::Serialization(format!("unsealed {name}: {e}")))
    }

    /// The request with its sealed fields opened; a row written before
    /// the migration is answered as stored. Its fields are opened in one
    /// batch ([`Self::open_all`]).
    async fn open(&self, stored: StoredRequest) -> Result<ToolApprovalRequest, RepositoryError> {
        let mut opened = self.open_all(vec![stored], RequestFields::Whole).await?;
        opened.pop().ok_or_else(|| {
            RepositoryError::Database("unseal approval request: nothing answered".to_string())
        })
    }

    /// The requests with their sealed fields opened, in their order.
    ///
    /// Every sealed field of every row is opened in one Transit batch per
    /// tenant key ([`SecretsManager::decrypt_batch`]), not one round trip per
    /// field: until 2026-12-13 a person's 45 pending requests took about 120
    /// serial decrypts and 9 s to list. A field that does not open fails the
    /// read, as before.
    ///
    /// `opened` names the fields answered; the rest are left out, cleared
    /// ([`RequestFields::narrow`]) and not decrypted.
    async fn open_all(
        &self,
        stored: Vec<StoredRequest>,
        opened: RequestFields,
    ) -> Result<Vec<ToolApprovalRequest>, RepositoryError> {
        let mut requests = Vec::with_capacity(stored.len());
        let mut sealed: BTreeMap<String, Vec<(usize, SealedField, String)>> = BTreeMap::new();
        for (at, row) in stored.into_iter().enumerate() {
            let request = row.request;
            if row.sealed {
                let fields = sealed.entry(transit_key(&request.tenant_id)).or_default();
                if opened.answers_arguments(&request) {
                    fields.push((
                        at,
                        SealedField::Arguments,
                        ciphertext_of("arguments", &request.arguments)?,
                    ));
                    if let Some(precondition) = &request.precondition {
                        fields.push((
                            at,
                            SealedField::Precondition,
                            ciphertext_of("precondition", precondition)?,
                        ));
                    }
                }
                if opened.answers_contexts_and_result() {
                    if let Some(contexts) = &request.contexts {
                        fields.push((
                            at,
                            SealedField::Contexts,
                            ciphertext_of("contexts", contexts)?,
                        ));
                    }
                    if let Some(result) = &request.result {
                        fields.push((at, SealedField::Result, ciphertext_of("result", result)?));
                    }
                }
                fields.push((at, SealedField::Summary, request.summary.clone()));
                if let Some(error) = &request.error {
                    fields.push((at, SealedField::Error, error.clone()));
                }
            }
            requests.push(opened.narrow(request));
        }
        sealed.retain(|_, fields| !fields.is_empty());
        for (key, fields) in sealed {
            let ciphertexts: Vec<String> = fields.iter().map(|(_, _, c)| c.clone()).collect();
            let began = std::time::Instant::now();
            let opened = self.secrets.decrypt_batch(&key, &ciphertexts).await;
            crate::infrastructure::server_timing::record(
                crate::infrastructure::server_timing::DECRYPT,
                began.elapsed(),
            );
            let opened = opened
                .map_err(|e| RepositoryError::Database(format!("unseal approval requests: {e}")))?;
            if opened.len() != fields.len() {
                return Err(RepositoryError::Database(
                    "unseal approval requests: the batch answered another count".to_string(),
                ));
            }
            for ((at, field, _), bytes) in fields.into_iter().zip(opened) {
                let request = &mut requests[at];
                match field {
                    SealedField::Arguments => request.arguments = json_of("arguments", &bytes)?,
                    SealedField::Contexts => request.contexts = Some(json_of("contexts", &bytes)?),
                    SealedField::Summary => request.summary = text_of("summary", bytes)?,
                    SealedField::Result => request.result = Some(json_of("result", &bytes)?),
                    SealedField::Error => request.error = Some(text_of("error", bytes)?),
                    SealedField::Precondition => {
                        request.precondition = Some(json_of("precondition", &bytes)?)
                    }
                }
            }
        }
        Ok(requests)
    }
}

/// What a stored secret write says of its value.
struct HeldWrite {
    arguments: Value,
    summary: String,
    result: Option<Value>,
}

impl HeldWrite {
    /// The same without the value's `sha256` and `length`; None when neither
    /// the arguments nor the result names a `sha256`.
    fn without_value_digest(&self) -> Option<Self> {
        fn without(held: &Value) -> Option<Value> {
            let mut cleared = held.clone();
            let map = cleared.as_object_mut()?;
            map.remove("sha256")?;
            map.remove("length");
            Some(cleared)
        }
        let arguments = without(&self.arguments);
        let result = self.result.as_ref().and_then(without);
        if arguments.is_none() && result.is_none() {
            return None;
        }
        let summary = if arguments.is_some() {
            self.summary
                .lines()
                .filter(|line| !line.starts_with("sha256: ") && !line.starts_with("length: "))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            self.summary.clone()
        };
        Some(Self {
            arguments: arguments.unwrap_or_else(|| self.arguments.clone()),
            summary,
            result: result.or_else(|| self.result.clone()),
        })
    }
}

/// A sealed field of a stored request.
#[derive(Clone, Copy)]
enum SealedField {
    Arguments,
    Contexts,
    Summary,
    Result,
    Error,
    Precondition,
}

/// The ciphertext a sealed JSON field holds.
fn ciphertext_of(name: &str, value: &Value) -> Result<String, RepositoryError> {
    value.as_str().map(str::to_string).ok_or_else(|| {
        RepositoryError::Serialization(format!("sealed {name} is not a ciphertext string"))
    })
}

fn json_of(name: &str, bytes: &[u8]) -> Result<Value, RepositoryError> {
    serde_json::from_slice(bytes)
        .map_err(|e| RepositoryError::Serialization(format!("unsealed {name}: {e}")))
}

fn text_of(name: &str, bytes: Vec<u8>) -> Result<String, RepositoryError> {
    String::from_utf8(bytes)
        .map_err(|e| RepositoryError::Serialization(format!("unsealed {name}: {e}")))
}

/// The requests as stored, their sealed fields left sealed.
fn still_sealed(stored: Vec<StoredRequest>) -> Vec<ToolApprovalRequest> {
    stored.into_iter().map(|s| s.request).collect()
}

fn column<'r, T>(row: &'r PgRow, name: &str) -> Result<T, RepositoryError>
where
    T: sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    row.try_get(name)
        .map_err(|e| RepositoryError::Serialization(format!("{name}: {e}")))
}

fn tenant(value: String) -> Result<TenantId, RepositoryError> {
    TenantId::new(value).map_err(|e| RepositoryError::Serialization(format!("tenant_id: {e}")))
}

fn hydrate_request(row: &PgRow) -> Result<StoredRequest, RepositoryError> {
    let status_text: String = column(row, "status")?;
    let status = ToolApprovalStatus::parse(&status_text).ok_or_else(|| {
        RepositoryError::Serialization(format!("unknown approval status: {status_text}"))
    })?;
    let policy_id: Option<Uuid> = column(row, "policy_id")?;
    let workload_initiator: Option<Value> = column(row, "workload_initiator")?;
    let request = ToolApprovalRequest {
        key_scopes: column(row, "key_scopes")?,
        // AEGIS ADR-164 W9 (migration 095): the workload whose call waits;
        // not sealed, it holds no argument and no value.
        workload_initiator: workload_initiator
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| RepositoryError::Serialization(format!("workload_initiator: {e}")))?,
        id: ToolApprovalId(column(row, "id")?),
        tenant_id: tenant(column(row, "tenant_id")?)?,
        user_sub: column(row, "user_sub")?,
        execution_id: ExecutionId(column(row, "execution_id")?),
        agent_id: AgentId(column(row, "agent_id")?),
        tool_name: column(row, "tool_name")?,
        arguments: column(row, "arguments")?,
        summary: column(row, "summary")?,
        binding_id: column(row, "binding_id")?,
        security_context_name: column(row, "security_context_name")?,
        conversation_id: column(row, "conversation_id")?,
        schedule_id: column(row, "schedule_id")?,
        schedule_name: column(row, "schedule_name")?,
        profile_id: column(row, "profile_id")?,
        contexts: column(row, "contexts")?,
        policy_id: policy_id.map(ToolApprovalPolicyId),
        status,
        created_at: column(row, "created_at")?,
        decided_at: column(row, "decided_at")?,
        decided_by: column(row, "decided_by")?,
        result: column(row, "result")?,
        error: column(row, "error")?,
        profile_bounds: column::<Option<Vec<Uuid>>>(row, "profile_bounds")?.unwrap_or_default(),
        admitted_by: column::<Option<serde_json::Value>>(row, "admitted_by")?
            .and_then(|value| serde_json::from_value(value).ok()),
        // AEGIS ADR-151 P2 (migration 195): sealed, opened with the
        // arguments.
        precondition: column(row, "precondition")?,
    };
    Ok(StoredRequest {
        request,
        sealed: column(row, "sealed")?,
    })
}

fn hydrate_policy(row: &PgRow) -> Result<ToolApprovalPolicy, RepositoryError> {
    let effect_text: String = column(row, "effect")?;
    let effect = ToolApprovalPolicyEffect::parse(&effect_text).ok_or_else(|| {
        RepositoryError::Serialization(format!("unknown approval policy effect: {effect_text}"))
    })?;
    Ok(ToolApprovalPolicy {
        id: ToolApprovalPolicyId(column(row, "id")?),
        tenant_id: tenant(column(row, "tenant_id")?)?,
        user_sub: column(row, "user_sub")?,
        tool_name: column(row, "tool_name")?,
        binding_id: column(row, "binding_id")?,
        profile_id: column(row, "profile_id")?,
        effect,
        created_at: column(row, "created_at")?,
        created_by: column(row, "created_by")?,
        revoked_at: column(row, "revoked_at")?,
    })
}

#[async_trait]
impl ToolApprovalRepository for PostgresToolApprovalRepository {
    async fn insert_request(&self, request: &ToolApprovalRequest) -> Result<(), RepositoryError> {
        let tenant_id = &request.tenant_id;
        let arguments = self.seal_json(tenant_id, &request.arguments).await?;
        let contexts = match &request.contexts {
            Some(contexts) => Some(self.seal_json(tenant_id, contexts).await?),
            None => None,
        };
        let summary = self.seal(tenant_id, request.summary.as_bytes()).await?;
        let result = match &request.result {
            Some(result) => Some(self.seal_json(tenant_id, result).await?),
            None => None,
        };
        let error = match &request.error {
            Some(error) => Some(self.seal(tenant_id, error.as_bytes()).await?),
            None => None,
        };
        // AEGIS ADR-151 P2 (migration 195): sealed, as the arguments its
        // value is taken from are.
        let precondition = match &request.precondition {
            Some(precondition) => Some(self.seal_json(tenant_id, precondition).await?),
            None => None,
        };
        sqlx::query(&format!(
            "INSERT INTO tool_approval_requests ({REQUEST_COLUMNS}) VALUES \
             ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, TRUE, $23, $24, $25, $26)"
        ))
        .bind(request.id.0)
        .bind(request.tenant_id.as_str())
        .bind(&request.user_sub)
        .bind(request.execution_id.0)
        .bind(request.agent_id.0)
        .bind(&request.tool_name)
        .bind(&arguments)
        .bind(&summary)
        .bind(&request.binding_id)
        .bind(&request.security_context_name)
        .bind(request.policy_id.map(|p| p.0))
        .bind(request.status.as_str())
        .bind(request.created_at)
        .bind(request.decided_at)
        .bind(&request.decided_by)
        .bind(&result)
        .bind(&error)
        .bind(&request.conversation_id)
        .bind(request.schedule_id)
        .bind(request.profile_id)
        .bind(&contexts)
        .bind(
            request
                .workload_initiator
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| RepositoryError::Serialization(e.to_string()))?,
        )
        .bind(&request.profile_bounds)
        .bind(
            request
                .admitted_by
                .as_ref()
                .map(|admitted| serde_json::json!(admitted)),
        )
        .bind(&precondition)
        .bind(&request.key_scopes)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn find_request(
        &self,
        id: ToolApprovalId,
    ) -> Result<Option<ToolApprovalRequest>, RepositoryError> {
        let row = sqlx::query(&format!(
            "SELECT {READ_COLUMNS} FROM tool_approval_requests WHERE id = $1"
        ))
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await?;
        match row.as_ref().map(hydrate_request).transpose()? {
            Some(stored) => Ok(Some(self.open(stored).await?)),
            None => Ok(None),
        }
    }

    async fn find_request_for_user(
        &self,
        id: ToolApprovalId,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> Result<Option<ToolApprovalRequest>, RepositoryError> {
        let row = sqlx::query(&format!(
            "SELECT {READ_COLUMNS} FROM tool_approval_requests \
             WHERE {OWNED_BY_USER} AND id = $3"
        ))
        .bind(tenant_id.as_str())
        .bind(user_sub)
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await?;
        match row.as_ref().map(hydrate_request).transpose()? {
            Some(stored) => Ok(Some(self.open(stored).await?)),
            None => Ok(None),
        }
    }

    async fn list_requests_for_user(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        workloads: bool,
        status: Option<ToolApprovalStatus>,
        page: RequestPage,
        fields: RequestFields,
    ) -> Result<Vec<ToolApprovalRequest>, RepositoryError> {
        let (before_at, before_id, limit) = page_binds(page)?;
        let rows = sqlx::query(&format!(
            "SELECT {READ_COLUMNS} FROM tool_approval_requests \
             WHERE tenant_id = $1 \
             AND (user_sub = $2 \
             OR ($7 AND (workload_initiator IS NOT NULL OR tool_name = $8 \
             OR security_context_name = $9 \
             OR ($12::BOOL AND tool_name = ANY($13::TEXT[]))))) \
             AND ($3::TEXT IS NULL OR status = $3) \
             AND ($4::TIMESTAMPTZ IS NULL OR (created_at, id) < ($4, $5)) \
             AND (NOT $10::BOOL OR tool_name = ANY($11::TEXT[])) \
             ORDER BY created_at DESC, id DESC LIMIT $6"
        ))
        .bind(tenant_id.as_str())
        .bind(user_sub)
        .bind(status.map(|s| s.as_str()))
        .bind(before_at)
        .bind(before_id)
        .bind(limit)
        .bind(workloads)
        .bind(crate::domain::tool_approval::ENVIRONMENT_ENTER_TOOL)
        .bind(crate::domain::tool_approval::TEAM_HOST_ADMIN_STEP_CONTEXT)
        .bind(page.state_applies)
        .bind(STATE_APPLY_TOOLS.map(String::from).to_vec())
        // A team's approvers are also listed its people's secret changes, as
        // [`ToolApprovalRequest::is_team_secret_change`] says.
        .bind(tenant_id.is_team())
        .bind(
            crate::domain::tool_approval::SECRET_WARNED_TOOLS
                .map(String::from)
                .to_vec(),
        )
        .fetch_all(&self.pool)
        .await?;
        let stored = rows.iter().map(hydrate_request).collect::<Result<_, _>>()?;
        self.open_all(stored, fields).await
    }

    async fn list_requests(
        &self,
        status: Option<ToolApprovalStatus>,
        page: RequestPage,
    ) -> Result<Vec<ToolApprovalRequest>, RepositoryError> {
        let (before_at, before_id, limit) = page_binds(page)?;
        let rows = sqlx::query(&format!(
            "SELECT {READ_COLUMNS} FROM tool_approval_requests \
             WHERE ($1::TEXT IS NULL OR status = $1) \
             AND ($2::TIMESTAMPTZ IS NULL OR (created_at, id) < ($2, $3)) \
             AND (NOT $5::BOOL OR tool_name = ANY($6::TEXT[])) \
             ORDER BY created_at DESC, id DESC LIMIT $4"
        ))
        .bind(status.map(|s| s.as_str()))
        .bind(before_at)
        .bind(before_id)
        .bind(limit)
        .bind(page.state_applies)
        .bind(STATE_APPLY_TOOLS.map(String::from).to_vec())
        .fetch_all(&self.pool)
        .await?;
        // The operator's read: answered sealed, nothing decrypted.
        Ok(still_sealed(
            rows.iter().map(hydrate_request).collect::<Result<_, _>>()?,
        ))
    }

    async fn tenants_with_requests_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<TenantId>, RepositoryError> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT DISTINCT tenant_id FROM tool_approval_requests WHERE created_at >= $1",
        )
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(|(t,)| tenant(t)).collect()
    }

    async fn decide_pending(
        &self,
        id: ToolApprovalId,
        status: ToolApprovalStatus,
        decided_by: Option<&str>,
        decided_at: DateTime<Utc>,
    ) -> Result<Option<ToolApprovalRequest>, RepositoryError> {
        let row = sqlx::query(&format!(
            "UPDATE tool_approval_requests SET status = $2, decided_by = $3, decided_at = $4, \
             run_until = CASE WHEN $2 IN ('approved_once', 'approved_always') \
             THEN $4::timestamptz + make_interval(secs => {RUN_LEASE_SECONDS}) END, \
             run_started = $2 IN ('approved_once', 'approved_always') \
             WHERE id = $1 AND status = 'pending' RETURNING {READ_COLUMNS}"
        ))
        .bind(id.0)
        .bind(status.as_str())
        .bind(decided_by)
        .bind(decided_at)
        .fetch_optional(&self.pool)
        .await?;
        match row.as_ref().map(hydrate_request).transpose()? {
            Some(stored) => Ok(Some(self.open(stored).await?)),
            None => Ok(None),
        }
    }

    async fn record_outcome(
        &self,
        id: ToolApprovalId,
        result: Option<&Value>,
        error: Option<&str>,
    ) -> Result<(), RepositoryError> {
        let Some(row) =
            sqlx::query("SELECT tenant_id, sealed FROM tool_approval_requests WHERE id = $1")
                .bind(id.0)
                .fetch_optional(&self.pool)
                .await?
        else {
            return Ok(());
        };
        let tenant_id = tenant(column(&row, "tenant_id")?)?;
        let sealed: bool = column(&row, "sealed")?;
        // A row written before the migration keeps its fields as stored.
        let (result, error) = if sealed {
            let result = match result {
                Some(result) => Some(self.seal_json(&tenant_id, result).await?),
                None => None,
            };
            let error = match error {
                Some(error) => Some(self.seal(&tenant_id, error.as_bytes()).await?),
                None => None,
            };
            (result, error)
        } else {
            (result.cloned(), error.map(str::to_string))
        };
        sqlx::query("UPDATE tool_approval_requests SET result = $2, error = $3 WHERE id = $1")
            .bind(id.0)
            .bind(result)
            .bind(error)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn hold_run(
        &self,
        id: ToolApprovalId,
        until: DateTime<Utc>,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            "UPDATE tool_approval_requests SET run_until = $2 \
             WHERE id = $1 AND run_until IS NOT NULL AND result IS NULL AND error IS NULL",
        )
        .bind(id.0)
        .bind(until)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn queue_run(
        &self,
        id: ToolApprovalId,
        from: DateTime<Utc>,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            "UPDATE tool_approval_requests SET run_until = $2 \
             WHERE id = $1 AND NOT run_started AND result IS NULL AND error IS NULL",
        )
        .bind(id.0)
        .bind(from)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn pass_run(
        &self,
        id: ToolApprovalId,
        from: DateTime<Utc>,
    ) -> Result<(), RepositoryError> {
        sqlx::query(
            "UPDATE tool_approval_requests SET run_until = $2, run_started = false \
             WHERE id = $1 AND run_until IS NOT NULL AND result IS NULL AND error IS NULL",
        )
        .bind(id.0)
        .bind(from)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn take_lost_run(
        &self,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
        not: &[ToolApprovalId],
    ) -> Result<Option<LostRun>, RepositoryError> {
        let not: Vec<Uuid> = not.iter().map(|id| id.0).collect();
        let row = sqlx::query(&format!(
            "UPDATE tool_approval_requests SET run_until = $2, run_started = true \
             FROM (SELECT id AS lost_id, run_started AS was_started \
                 FROM tool_approval_requests \
                 WHERE run_until < $1 AND result IS NULL AND error IS NULL \
                 AND NOT (id = ANY($3)) \
                 ORDER BY run_until LIMIT 1 FOR UPDATE SKIP LOCKED) lost \
             WHERE id = lost.lost_id \
             RETURNING {READ_COLUMNS}, lost.was_started"
        ))
        .bind(now)
        .bind(until)
        .bind(not)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(LostRun {
            started: column(&row, "was_started")?,
            request: self.open(hydrate_request(&row)?).await?,
        }))
    }

    async fn expire_pending_before(
        &self,
        cutoff: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Vec<ToolApprovalRequest>, RepositoryError> {
        let rows = sqlx::query(&format!(
            "UPDATE tool_approval_requests SET status = 'expired', decided_at = $2 \
             WHERE status = 'pending' AND created_at <= $1 RETURNING {READ_COLUMNS}"
        ))
        .bind(cutoff)
        .bind(now)
        .fetch_all(&self.pool)
        .await?;
        // The sweep publishes only ids and statuses: nothing is decrypted.
        Ok(still_sealed(
            rows.iter().map(hydrate_request).collect::<Result<_, _>>()?,
        ))
    }

    async fn insert_policy(&self, policy: &ToolApprovalPolicy) -> Result<(), RepositoryError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(policy_lock_key(policy))
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE tool_approval_policies SET revoked_at = $5 \
             WHERE tenant_id = $1 AND user_sub = $2 AND tool_name = $3 \
             AND binding_id IS NOT DISTINCT FROM $4 AND profile_id IS NOT DISTINCT FROM $6 \
             AND revoked_at IS NULL",
        )
        .bind(policy.tenant_id.as_str())
        .bind(&policy.user_sub)
        .bind(&policy.tool_name)
        .bind(&policy.binding_id)
        .bind(policy.created_at)
        .bind(policy.profile_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(&format!(
            "INSERT INTO tool_approval_policies ({POLICY_COLUMNS}) VALUES \
             ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"
        ))
        .bind(policy.id.0)
        .bind(policy.tenant_id.as_str())
        .bind(&policy.user_sub)
        .bind(&policy.tool_name)
        .bind(&policy.binding_id)
        .bind(policy.effect.as_str())
        .bind(policy.created_at)
        .bind(&policy.created_by)
        .bind(policy.revoked_at)
        .bind(policy.profile_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn find_active_policy(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        tool_name: &str,
        binding_id: Option<&str>,
        profile_id: Option<Uuid>,
    ) -> Result<Option<ToolApprovalPolicy>, RepositoryError> {
        let row = sqlx::query(&format!(
            "SELECT {POLICY_COLUMNS} FROM tool_approval_policies \
             WHERE tenant_id = $1 AND user_sub = $2 AND tool_name = $3 \
             AND binding_id IS NOT DISTINCT FROM $4 AND profile_id IS NOT DISTINCT FROM $5 \
             AND revoked_at IS NULL \
             ORDER BY created_at DESC LIMIT 1"
        ))
        .bind(tenant_id.as_str())
        .bind(user_sub)
        .bind(tool_name)
        .bind(binding_id)
        .bind(profile_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref().map(hydrate_policy).transpose()
    }

    async fn revoke_profile_policies(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        profile_id: Uuid,
        revoked_at: DateTime<Utc>,
    ) -> Result<u64, RepositoryError> {
        let done = sqlx::query(
            "UPDATE tool_approval_policies SET revoked_at = $4 \
             WHERE tenant_id = $1 AND user_sub = $2 AND profile_id = $3 AND revoked_at IS NULL",
        )
        .bind(tenant_id.as_str())
        .bind(user_sub)
        .bind(profile_id)
        .bind(revoked_at)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    async fn schedule_of_run(
        &self,
        execution_id: ExecutionId,
    ) -> Result<Option<Uuid>, RepositoryError> {
        // The agent run's own schedule, else the schedule of the workflow
        // run it is a state of (a workflow's agent states carry none). That
        // workflow run is named in the agent run's stored input; the column
        // `executions.workflow_execution_id` is never written. A value that
        // is no UUID names none, and is not cast.
        let row = sqlx::query(
            "SELECT COALESCE(e.schedule_id, we.schedule_id) AS schedule_id \
             FROM executions e \
             LEFT JOIN workflow_executions we ON we.id = CASE \
                 WHEN e.input->>'workflow_execution_id' \
                      ~ '^[0-9a-fA-F]{8}-([0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}$' \
                 THEN (e.input->>'workflow_execution_id')::uuid END \
             WHERE e.id = $1",
        )
        .bind(execution_id.0)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => column(&row, "schedule_id"),
            None => Ok(None),
        }
    }

    async fn list_active_policies(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> Result<Vec<ToolApprovalPolicy>, RepositoryError> {
        let rows = sqlx::query(&format!(
            "SELECT {POLICY_COLUMNS} FROM tool_approval_policies \
             WHERE tenant_id = $1 AND user_sub = $2 AND revoked_at IS NULL \
             ORDER BY created_at DESC"
        ))
        .bind(tenant_id.as_str())
        .bind(user_sub)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(hydrate_policy).collect()
    }

    async fn revoke_policy(
        &self,
        id: ToolApprovalPolicyId,
        tenant_id: &TenantId,
        user_sub: &str,
        revoked_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        let done = sqlx::query(
            "UPDATE tool_approval_policies SET revoked_at = $4 \
             WHERE id = $1 AND tenant_id = $2 AND user_sub = $3 AND revoked_at IS NULL",
        )
        .bind(id.0)
        .bind(tenant_id.as_str())
        .bind(user_sub)
        .bind(revoked_at)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    async fn revoke_binding_policies(
        &self,
        binding_id: &str,
        revoked_at: DateTime<Utc>,
    ) -> Result<u64, RepositoryError> {
        let done = sqlx::query(
            "UPDATE tool_approval_policies SET revoked_at = $2 \
             WHERE binding_id = $1 AND revoked_at IS NULL",
        )
        .bind(binding_id)
        .bind(revoked_at)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    async fn rename_binding_policies(
        &self,
        binding_id: &str,
        from: &str,
        to: &str,
    ) -> Result<u64, RepositoryError> {
        let done = sqlx::query(
            "UPDATE tool_approval_policies \
             SET tool_name = $3 || '.' || substr(tool_name, length($2) + 2) \
             WHERE binding_id = $1 AND revoked_at IS NULL \
             AND left(tool_name, length($2) + 1) = $2 || '.'",
        )
        .bind(binding_id)
        .bind(from)
        .bind(to)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }
}

/// In-process form of [`ToolApprovalRepository`], with the same rules as
/// the PostgreSQL form.
#[derive(Default)]
pub struct InMemoryToolApprovalRepository {
    requests: RwLock<HashMap<ToolApprovalId, ToolApprovalRequest>>,
    policies: RwLock<HashMap<ToolApprovalPolicyId, ToolApprovalPolicy>>,
    /// The runs schedules started, with each schedule's name: what the
    /// PostgreSQL form reads from the execution records and `schedules`.
    runs: RwLock<HashMap<ExecutionId, (Uuid, String)>>,
    /// Until when each approved call is held by the node that runs it, and
    /// whether a node began it.
    holds: RwLock<HashMap<ToolApprovalId, (DateTime<Utc>, bool)>>,
    /// The next revocation of a binding's policies fails.
    #[cfg(test)]
    pub(crate) next_revoke_fails: std::sync::atomic::AtomicBool,
}

impl InMemoryToolApprovalRepository {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that `execution_id` is a run of the schedule `schedule_id`
    /// named `name`: [`ToolApprovalRepository::schedule_of_run`] answers it,
    /// and a request stored with that schedule is read with its name.
    pub async fn bind_run_to_schedule(
        &self,
        execution_id: ExecutionId,
        schedule_id: Uuid,
        name: &str,
    ) {
        self.runs
            .write()
            .await
            .insert(execution_id, (schedule_id, name.to_string()));
    }
}

/// A page's binds: the cursor's time and id (both `NULL` from the newest)
/// and the `LIMIT` (`NULL`, PostgreSQL's "no limit", for the whole list).
type PageBinds = (Option<DateTime<Utc>>, Option<Uuid>, Option<i64>);

fn page_binds(page: RequestPage) -> Result<PageBinds, RepositoryError> {
    let before_at = match page.before {
        Some(cursor) => Some(
            DateTime::<Utc>::from_timestamp_micros(cursor.created_at_micros).ok_or_else(|| {
                RepositoryError::Serialization(format!(
                    "a page cursor's time is out of range: {}",
                    cursor.created_at_micros
                ))
            })?,
        ),
        None => None,
    };
    let limit = page.limit.map(|l| i64::try_from(l).unwrap_or(i64::MAX));
    Ok((before_at, page.before.map(|c| c.id.0), limit))
}

#[async_trait]
impl ToolApprovalRepository for InMemoryToolApprovalRepository {
    async fn insert_request(&self, request: &ToolApprovalRequest) -> Result<(), RepositoryError> {
        let mut requests = self.requests.write().await;
        if requests.contains_key(&request.id) {
            return Err(RepositoryError::Database(format!(
                "approval request {} already exists",
                request.id
            )));
        }
        let mut stored = request.clone();
        stored.schedule_name = match stored.schedule_id {
            Some(schedule_id) => self
                .runs
                .read()
                .await
                .values()
                .find(|(id, _)| *id == schedule_id)
                .map(|(_, name)| name.clone()),
            None => None,
        };
        requests.insert(request.id, stored);
        Ok(())
    }

    async fn find_request(
        &self,
        id: ToolApprovalId,
    ) -> Result<Option<ToolApprovalRequest>, RepositoryError> {
        Ok(self.requests.read().await.get(&id).cloned())
    }

    async fn find_request_for_user(
        &self,
        id: ToolApprovalId,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> Result<Option<ToolApprovalRequest>, RepositoryError> {
        Ok(self
            .requests
            .read()
            .await
            .get(&id)
            .filter(|r| r.belongs_to(tenant_id, user_sub))
            .cloned())
    }

    async fn list_requests_for_user(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        workloads: bool,
        status: Option<ToolApprovalStatus>,
        page: RequestPage,
        fields: RequestFields,
    ) -> Result<Vec<ToolApprovalRequest>, RepositoryError> {
        Ok(page
            .of(self
                .requests
                .read()
                .await
                .values()
                .filter(|r| {
                    r.belongs_to(tenant_id, user_sub)
                        || (workloads && &r.tenant_id == tenant_id && r.is_answered_by_approvers())
                })
                .filter(|r| status.is_none_or(|s| r.status == s))
                .cloned()
                .collect())
            .into_iter()
            .map(|r| fields.narrow(r))
            .collect())
    }

    async fn list_requests(
        &self,
        status: Option<ToolApprovalStatus>,
        page: RequestPage,
    ) -> Result<Vec<ToolApprovalRequest>, RepositoryError> {
        Ok(page.of(self
            .requests
            .read()
            .await
            .values()
            .filter(|r| status.is_none_or(|s| r.status == s))
            .cloned()
            .collect()))
    }

    async fn tenants_with_requests_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<TenantId>, RepositoryError> {
        let mut tenants: Vec<TenantId> = Vec::new();
        for r in self.requests.read().await.values() {
            if r.created_at >= since && !tenants.contains(&r.tenant_id) {
                tenants.push(r.tenant_id.clone());
            }
        }
        Ok(tenants)
    }

    async fn decide_pending(
        &self,
        id: ToolApprovalId,
        status: ToolApprovalStatus,
        decided_by: Option<&str>,
        decided_at: DateTime<Utc>,
    ) -> Result<Option<ToolApprovalRequest>, RepositoryError> {
        let mut requests = self.requests.write().await;
        match requests.get_mut(&id) {
            Some(request) if request.status == ToolApprovalStatus::Pending => {
                request.status = status;
                request.decided_by = decided_by.map(str::to_string);
                request.decided_at = Some(decided_at);
                if matches!(
                    status,
                    ToolApprovalStatus::ApprovedOnce | ToolApprovalStatus::ApprovedAlways
                ) {
                    let until = decided_at + chrono::Duration::seconds(RUN_LEASE_SECONDS);
                    self.holds.write().await.insert(id, (until, true));
                }
                Ok(Some(request.clone()))
            }
            _ => Ok(None),
        }
    }

    async fn record_outcome(
        &self,
        id: ToolApprovalId,
        result: Option<&Value>,
        error: Option<&str>,
    ) -> Result<(), RepositoryError> {
        if let Some(request) = self.requests.write().await.get_mut(&id) {
            request.result = result.cloned();
            request.error = error.map(str::to_string);
        }
        Ok(())
    }

    async fn hold_run(
        &self,
        id: ToolApprovalId,
        until: DateTime<Utc>,
    ) -> Result<(), RepositoryError> {
        if let Some((held, _)) = self.holds.write().await.get_mut(&id) {
            *held = until;
        }
        Ok(())
    }

    async fn queue_run(
        &self,
        id: ToolApprovalId,
        from: DateTime<Utc>,
    ) -> Result<(), RepositoryError> {
        let mut holds = self.holds.write().await;
        holds.entry(id).or_insert((from, false));
        Ok(())
    }

    async fn pass_run(
        &self,
        id: ToolApprovalId,
        from: DateTime<Utc>,
    ) -> Result<(), RepositoryError> {
        if let Some(hold) = self.holds.write().await.get_mut(&id) {
            *hold = (from, false);
        }
        Ok(())
    }

    async fn take_lost_run(
        &self,
        now: DateTime<Utc>,
        until: DateTime<Utc>,
        not: &[ToolApprovalId],
    ) -> Result<Option<LostRun>, RepositoryError> {
        // The requests first, as `decide_pending` locks them.
        let requests = self.requests.read().await;
        let mut holds = self.holds.write().await;
        let without_outcome = |id: &ToolApprovalId| {
            requests
                .get(id)
                .is_some_and(|r| r.result.is_none() && r.error.is_none())
        };
        let lost = holds
            .iter()
            .filter(|(id, (held, _))| *held < now && without_outcome(id) && !not.contains(id))
            .min_by_key(|(_, (held, _))| *held)
            .map(|(id, (_, started))| (*id, *started));
        let Some((id, started)) = lost else {
            return Ok(None);
        };
        holds.insert(id, (until, true));
        let request = requests.get(&id).cloned();
        Ok(request.map(|request| LostRun { request, started }))
    }

    async fn expire_pending_before(
        &self,
        cutoff: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Vec<ToolApprovalRequest>, RepositoryError> {
        let mut expired = Vec::new();
        for request in self.requests.write().await.values_mut() {
            if request.status == ToolApprovalStatus::Pending && request.created_at <= cutoff {
                request.status = ToolApprovalStatus::Expired;
                request.decided_at = Some(now);
                expired.push(request.clone());
            }
        }
        Ok(expired)
    }

    async fn insert_policy(&self, policy: &ToolApprovalPolicy) -> Result<(), RepositoryError> {
        let mut policies = self.policies.write().await;
        for other in policies.values_mut() {
            if other.tenant_id == policy.tenant_id
                && other.user_sub == policy.user_sub
                && other.tool_name == policy.tool_name
                && other.binding_id == policy.binding_id
                && other.profile_id == policy.profile_id
                && other.revoked_at.is_none()
            {
                other.revoked_at = Some(policy.created_at);
            }
        }
        policies.insert(policy.id, policy.clone());
        Ok(())
    }

    async fn find_active_policy(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        tool_name: &str,
        binding_id: Option<&str>,
        profile_id: Option<Uuid>,
    ) -> Result<Option<ToolApprovalPolicy>, RepositoryError> {
        Ok(self
            .policies
            .read()
            .await
            .values()
            .filter(|p| {
                &p.tenant_id == tenant_id
                    && p.user_sub == user_sub
                    && p.tool_name == tool_name
                    && p.binding_id.as_deref() == binding_id
                    && p.profile_id == profile_id
                    && p.revoked_at.is_none()
            })
            .max_by_key(|p| p.created_at)
            .cloned())
    }

    async fn revoke_profile_policies(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
        profile_id: Uuid,
        revoked_at: DateTime<Utc>,
    ) -> Result<u64, RepositoryError> {
        let mut revoked = 0;
        for policy in self.policies.write().await.values_mut() {
            if &policy.tenant_id == tenant_id
                && policy.user_sub == user_sub
                && policy.profile_id == Some(profile_id)
                && policy.revoked_at.is_none()
            {
                policy.revoked_at = Some(revoked_at);
                revoked += 1;
            }
        }
        Ok(revoked)
    }

    async fn schedule_of_run(
        &self,
        execution_id: ExecutionId,
    ) -> Result<Option<Uuid>, RepositoryError> {
        Ok(self
            .runs
            .read()
            .await
            .get(&execution_id)
            .map(|(schedule_id, _)| *schedule_id))
    }

    async fn list_active_policies(
        &self,
        tenant_id: &TenantId,
        user_sub: &str,
    ) -> Result<Vec<ToolApprovalPolicy>, RepositoryError> {
        let mut policies: Vec<ToolApprovalPolicy> = self
            .policies
            .read()
            .await
            .values()
            .filter(|p| &p.tenant_id == tenant_id && p.user_sub == user_sub)
            .filter(|p| p.revoked_at.is_none())
            .cloned()
            .collect();
        policies.sort_by_key(|p| std::cmp::Reverse(p.created_at));
        Ok(policies)
    }

    async fn revoke_policy(
        &self,
        id: ToolApprovalPolicyId,
        tenant_id: &TenantId,
        user_sub: &str,
        revoked_at: DateTime<Utc>,
    ) -> Result<bool, RepositoryError> {
        match self.policies.write().await.get_mut(&id) {
            Some(policy)
                if &policy.tenant_id == tenant_id
                    && policy.user_sub == user_sub
                    && policy.revoked_at.is_none() =>
            {
                policy.revoked_at = Some(revoked_at);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn revoke_binding_policies(
        &self,
        binding_id: &str,
        revoked_at: DateTime<Utc>,
    ) -> Result<u64, RepositoryError> {
        #[cfg(test)]
        if self
            .next_revoke_fails
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(RepositoryError::Database("no database".to_string()));
        }
        let mut revoked = 0;
        for policy in self.policies.write().await.values_mut() {
            if policy.binding_id.as_deref() == Some(binding_id) && policy.revoked_at.is_none() {
                policy.revoked_at = Some(revoked_at);
                revoked += 1;
            }
        }
        Ok(revoked)
    }

    async fn rename_binding_policies(
        &self,
        binding_id: &str,
        from: &str,
        to: &str,
    ) -> Result<u64, RepositoryError> {
        let prefix = format!("{from}.");
        let mut renamed = 0;
        for policy in self.policies.write().await.values_mut() {
            if policy.binding_id.as_deref() != Some(binding_id) || policy.revoked_at.is_some() {
                continue;
            }
            if let Some(tool) = policy.tool_name.strip_prefix(&prefix) {
                policy.tool_name = format!("{to}.{tool}");
                renamed += 1;
            }
        }
        Ok(renamed)
    }
}
