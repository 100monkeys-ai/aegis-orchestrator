// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A person's yes to the `read` tools of a provider registration that names
//! an own MCP server (AEGIS ADR-157 D11, ADR-137; aegis-architecture
//! ITEM-522). A plan calls those tools with the credential of the person who
//! runs it, so that person confirms them first, on a card that lists them.
//!
//! The yes is one person's, for one registration, and covers exactly what
//! [`ReadGrant`] holds. It is compared by digest with what is stored when a
//! call is made, so a changed address, credential, tool or argument asks
//! again.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::domain::own_mcp::CredentialTemplate;
use crate::domain::provider_registration::{KindVia, ProviderRegistration};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;

/// `admin_audit_log.action` of a yes, of its end, and of a call made under it.
pub const READS_CONFIRMED_ACTION: &str = "provider.reads.confirmed";
pub const READS_ENDED_ACTION: &str = "provider.reads.ended";
pub const READ_CALLED_ACTION: &str = "provider.reads.called";

/// What the card says beside the tools it lists.
pub const READS_WARNING: &str = "Each plan you run through this provider calls these tools on this server with your credential, without asking you again. Whoever runs the server sees what is sent. That a tool only reads is the server's own word, which this platform cannot check.";

/// The own server a registration's tools are called on, as its binding is
/// stored. It holds no secret.
#[derive(Debug, Clone, PartialEq)]
pub struct OwnServer {
    pub binding_id: Uuid,
    /// The credential's name.
    pub label: String,
    /// The stored address, without what the template adds from the secret.
    pub address: String,
    pub template: Option<CredentialTemplate>,
    /// When its secret was last replaced.
    pub secret_replaced_at: Option<DateTime<Utc>>,
}

/// One kind's `read` tool and the arguments the registration gives it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GrantedRead {
    pub kind: String,
    pub tool: String,
    /// The fields of a resource the tool is given.
    pub fields: Vec<String>,
    /// The fixed arguments it is given beside them.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub args: Map<String, Value>,
}

/// What one yes covers.
#[derive(Debug, Clone, PartialEq)]
pub struct ReadGrant {
    pub registration_id: Uuid,
    pub registration: String,
    /// The version whose tools these are. A yes is to the tools, so it also
    /// covers another version that names the same ones.
    pub registration_version: i32,
    pub server: String,
    pub own: OwnServer,
    pub reads: Vec<GrantedRead>,
}

impl ReadGrant {
    /// What a yes to `registration` on `own` covers, or why there is none to
    /// give. A kind mapped to a code tool has no `read`: its tool runs code,
    /// so no yes here covers it. Nor is a kind of a stored API on that server.
    pub fn of(registration: &ProviderRegistration, own: OwnServer) -> Result<Self, String> {
        let name = &registration.spec.name;
        if registration.tenant_id.is_none() {
            return Err(format!("{name} is a platform provider"));
        }
        // One stored before this was refused may still name such a tool.
        if let Some(problem) = registration.spec.reads_that_write().into_iter().next() {
            return Err(problem);
        }
        let reads: Vec<GrantedRead> = registration
            .spec
            .kinds
            .iter()
            .filter_map(|k| match &k.via {
                KindVia::Tools {
                    api: None,
                    identity,
                    read,
                    shape,
                    ..
                } => Some(GrantedRead {
                    kind: k.kind.clone(),
                    tool: read.clone(),
                    fields: identity.clone(),
                    args: shape.as_ref().map(|s| s.args.clone()).unwrap_or_default(),
                }),
                KindVia::Tools { .. } | KindVia::Code { .. } => None,
            })
            .collect();
        if reads.is_empty() {
            return Err(format!("{name} maps no kind to a read tool"));
        }
        Ok(Self {
            registration_id: registration.id,
            registration: name.clone(),
            registration_version: registration.version,
            server: registration.spec.server.clone(),
            own,
            reads,
        })
    }

    /// The digest a yes is stored under.
    pub fn sha256(&self) -> String {
        let covers = json!([
            self.registration_id,
            self.server,
            self.own.binding_id,
            self.own.label,
            self.own.address,
            self.own.template,
            self.own.secret_replaced_at,
            self.reads,
        ]);
        crate::domain::run_tree::sha256_hex(covers.to_string().as_bytes())
    }

    /// The tool of `kind` this covers.
    pub fn read_of(&self, kind: &str) -> Option<&GrantedRead> {
        self.reads.iter().find(|r| r.kind == kind)
    }

    /// The arguments of the card that asks for it.
    pub fn card(&self) -> Value {
        json!({
            "provider": self.registration,
            "provider_version": self.registration_version,
            "server": self.server,
            "address": shown_address(&self.own.address),
            "credential": self.own.label,
            "credential_id": self.own.binding_id,
            "reads": self.reads,
            "warning": READS_WARNING,
            "covers_sha256": self.sha256(),
        })
    }
}

/// `address` as a card and an audit row show it. A query or a user part may
/// hold a key, so it is named and never shown.
pub fn shown_address(address: &str) -> String {
    let Ok(mut url) = url::Url::parse(address) else {
        return "an address that cannot be read".to_string();
    };
    let hidden = url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some();
    url.set_query(None);
    url.set_fragment(None);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if hidden {
        format!("{url} (and a part that is not shown, as it may hold a key)")
    } else {
        url.to_string()
    }
}

/// One stored yes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReadConfirmation {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub user_sub: String,
    pub registration_id: Uuid,
    pub registration: String,
    pub server: String,
    pub covers_sha256: String,
    /// The card it was given on.
    pub approval_id: Uuid,
    pub confirmed_at: DateTime<Utc>,
}

impl ReadConfirmation {
    pub fn new(tenant: &TenantId, user_sub: &str, grant: &ReadGrant, approval_id: Uuid) -> Self {
        Self {
            id: Uuid::new_v4(),
            tenant_id: tenant.clone(),
            user_sub: user_sub.to_string(),
            registration_id: grant.registration_id,
            registration: grant.registration.clone(),
            server: grant.server.clone(),
            covers_sha256: grant.sha256(),
            approval_id,
            confirmed_at: Utc::now(),
        }
    }

    /// `admin_audit_log.target_resource` of its rows.
    pub fn audit_target(&self) -> String {
        format!(
            "provider-registration:{}/{}",
            self.tenant_id.as_str(),
            self.registration
        )
    }
}

/// Where the confirmations stand, each act written with its audit row.
#[async_trait::async_trait]
pub trait ReadConfirmationRepository: Send + Sync {
    /// Store `confirmation`, ending the person's earlier one for the same
    /// registration.
    async fn confirm(&self, confirmation: &ReadConfirmation) -> Result<(), RepositoryError>;
    /// The person's standing confirmation of a registration.
    async fn find(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        registration_id: Uuid,
    ) -> Result<Option<ReadConfirmation>, RepositoryError>;
    /// The person's standing confirmations in a workspace, by provider.
    async fn list_for_user(
        &self,
        tenant: &TenantId,
        user_sub: &str,
    ) -> Result<Vec<ReadConfirmation>, RepositoryError>;
    /// The person takes one back. `false`: they have no such standing one.
    async fn withdraw(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        id: Uuid,
    ) -> Result<bool, RepositoryError>;
    /// End everyone's confirmation of a registration `actor` changes or
    /// removes.
    async fn end_for_registration(
        &self,
        registration_id: Uuid,
        actor: &str,
    ) -> Result<(), RepositoryError>;
    /// Record that `tool` is about to be called under `confirmation`.
    async fn record_call(
        &self,
        confirmation: &ReadConfirmation,
        tool: &str,
    ) -> Result<(), RepositoryError>;
}

/// The store without a database. Its log holds `(action, actor, id)`.
#[derive(Default)]
pub struct InMemoryReadConfirmationRepository {
    rows: parking_lot::Mutex<Vec<ReadConfirmation>>,
    log: parking_lot::Mutex<Vec<(&'static str, String, Uuid)>>,
}

impl InMemoryReadConfirmationRepository {
    /// What was audited, in order.
    pub fn log(&self) -> Vec<(&'static str, String, Uuid)> {
        self.log.lock().clone()
    }

    /// End every row `ends` picks, as `actor`, and say how many there were.
    fn end(&self, actor: &str, ends: impl Fn(&ReadConfirmation) -> bool) -> usize {
        let mut rows = self.rows.lock();
        let (ended, kept): (Vec<_>, Vec<_>) = rows.drain(..).partition(|r| ends(r));
        *rows = kept;
        let mut log = self.log.lock();
        for row in &ended {
            log.push((READS_ENDED_ACTION, actor.to_string(), row.id));
        }
        ended.len()
    }
}

#[async_trait::async_trait]
impl ReadConfirmationRepository for InMemoryReadConfirmationRepository {
    async fn confirm(&self, confirmation: &ReadConfirmation) -> Result<(), RepositoryError> {
        let c = confirmation;
        self.end(&c.user_sub, |r| {
            r.registration_id == c.registration_id && r.user_sub == c.user_sub
        });
        self.rows.lock().push(c.clone());
        self.log
            .lock()
            .push((READS_CONFIRMED_ACTION, c.user_sub.clone(), c.id));
        Ok(())
    }

    async fn find(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        registration_id: Uuid,
    ) -> Result<Option<ReadConfirmation>, RepositoryError> {
        let rows = self.rows.lock();
        Ok(rows
            .iter()
            .find(|r| {
                &r.tenant_id == tenant
                    && r.user_sub == user_sub
                    && r.registration_id == registration_id
            })
            .cloned())
    }

    async fn list_for_user(
        &self,
        tenant: &TenantId,
        user_sub: &str,
    ) -> Result<Vec<ReadConfirmation>, RepositoryError> {
        let mut rows: Vec<_> = self
            .rows
            .lock()
            .iter()
            .filter(|r| &r.tenant_id == tenant && r.user_sub == user_sub)
            .cloned()
            .collect();
        rows.sort_by(|a, b| a.registration.cmp(&b.registration));
        Ok(rows)
    }

    async fn withdraw(
        &self,
        tenant: &TenantId,
        user_sub: &str,
        id: Uuid,
    ) -> Result<bool, RepositoryError> {
        let ended = self.end(user_sub, |r| {
            r.id == id && &r.tenant_id == tenant && r.user_sub == user_sub
        });
        Ok(ended > 0)
    }

    async fn end_for_registration(
        &self,
        registration_id: Uuid,
        actor: &str,
    ) -> Result<(), RepositoryError> {
        self.end(actor, |r| r.registration_id == registration_id);
        Ok(())
    }

    async fn record_call(
        &self,
        confirmation: &ReadConfirmation,
        _tool: &str,
    ) -> Result<(), RepositoryError> {
        self.log.lock().push((
            READ_CALLED_ACTION,
            confirmation.user_sub.clone(),
            confirmation.id,
        ));
        Ok(())
    }
}

#[cfg(test)]
#[path = "provider_read_confirmation_tests.rs"]
mod tests;
