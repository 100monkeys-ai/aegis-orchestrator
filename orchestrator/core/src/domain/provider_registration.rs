// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Provider registrations (AEGIS ADR-157 D11, the Update of 2026-12-07): a
//! provider a `ProviderState` names is a registration, not code. It names
//! the MCP server its tools are called on (a platform server of the SEAL
//! gateway, or a workspace's own server, ADR-137) and its resource kinds,
//! each mapped one of two ways:
//!
//! - `mode: tools`: the server's `read`, `create` and optional `update` and
//!   `delete` tools, with the `identity` fields that name the object;
//! - `mode: code`: the server's code tool (`execute`) with a generator built
//!   into the orchestrator, which turns a resource into code no model wrote.
//!
//! A registration is workspace-scoped; a platform registration (no tenant)
//! is offered to every workspace. Cloudflare's is seeded by migration 074.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;

/// The kinds the `cloudflare` code generator turns into code.
pub const CLOUDFLARE_KINDS: &[&str] = &[
    "dns_record",
    "lb_monitor",
    "lb_pool",
    "load_balancer",
    "worker_route",
    "worker_domain",
    "worker_settings",
    "pages_project",
    "pages_domain",
];

/// The code generators built into the orchestrator, with the kinds each
/// generates.
pub const CODE_GENERATORS: &[(&str, &[&str])] = &[("cloudflare", CLOUDFLARE_KINDS)];

/// What a registration declares, as REST takes and answers it and as the
/// store keeps it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderRegistrationSpec {
    /// What a state's `spec.provider` names.
    pub name: String,
    /// The MCP server its tools are called on.
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub kinds: Vec<KindMapping>,
}

/// One resource kind and how it reaches the server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KindMapping {
    pub kind: String,
    #[serde(flatten)]
    pub via: KindVia,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum KindVia {
    /// A tool per operation.
    Tools {
        identity: Vec<String>,
        read: String,
        create: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        update: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delete: Option<String>,
    },
    /// A code tool, with code a built-in generator writes.
    Code { tool: String, generator: String },
}

/// 1-63 lowercase letters, digits, '-' or '.', starting with a letter or
/// digit: a registration's name, as a state's.
pub fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.')
}

fn server_ok(server: &str) -> bool {
    !server.is_empty()
        && server.len() <= 63
        && server
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && server
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn kind_ok(kind: &str) -> bool {
    !kind.is_empty()
        && kind.len() <= 63
        && kind.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && kind
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// A tool's name on its server: the server's prefix is the registration's.
fn tool_ok(tool: &str) -> bool {
    !tool.is_empty()
        && tool.len() <= 128
        && tool
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl ProviderRegistrationSpec {
    /// Every problem with the registration, or none.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if !name_ok(&self.name) {
            p.push(format!(
                "name {:?} must be 1-63 lowercase letters, digits, '-' or '.', starting with a letter or digit",
                self.name
            ));
        }
        if !server_ok(&self.server) {
            p.push(format!(
                "server {:?} must name an MCP server: lowercase letters, digits, '-' or '_'",
                self.server
            ));
        }
        if self.kinds.is_empty() {
            p.push("kinds must map at least one kind".into());
        }
        let mut seen = std::collections::HashSet::new();
        for (i, k) in self.kinds.iter().enumerate() {
            let at = format!("kinds[{i}]");
            if !kind_ok(&k.kind) {
                p.push(format!(
                    "{at}: kind {:?} must be lowercase letters, digits or '_', starting with a letter",
                    k.kind
                ));
            }
            if !seen.insert(k.kind.clone()) {
                p.push(format!("{at}: duplicate kind {:?}", k.kind));
            }
            let mut tool = |role: &str, t: &str| {
                if !tool_ok(t) {
                    p.push(format!(
                        "{at}: {role} tool {t:?} must be a tool name on the server, without the server's prefix"
                    ));
                }
            };
            match &k.via {
                KindVia::Code { tool: t, generator } => {
                    tool("code", t);
                    match CODE_GENERATORS.iter().find(|(g, _)| g == generator) {
                        None => p.push(format!(
                            "{at}: generator {generator:?} is not one of {}",
                            CODE_GENERATORS
                                .iter()
                                .map(|(g, _)| *g)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )),
                        Some((_, kinds)) if !kinds.contains(&k.kind.as_str()) => p.push(format!(
                            "{at}: generator {generator:?} does not generate {:?}; it generates {}",
                            k.kind,
                            kinds.join(", ")
                        )),
                        Some(_) => {}
                    }
                }
                KindVia::Tools {
                    identity,
                    read,
                    create,
                    update,
                    delete,
                } => {
                    tool("read", read);
                    tool("create", create);
                    if let Some(t) = update {
                        tool("update", t);
                    }
                    if let Some(t) = delete {
                        tool("delete", t);
                    }
                    if identity.is_empty() {
                        p.push(format!(
                            "{at}: identity must name the fields that name the object at the provider"
                        ));
                    }
                    for f in identity {
                        if f.is_empty() || ["id", "kind", "state"].contains(&f.as_str()) {
                            p.push(format!(
                                "{at}: identity field {f:?} is not a resource field"
                            ));
                        }
                    }
                }
            }
        }
        p
    }

    pub fn kind(&self, kind: &str) -> Option<&KindMapping> {
        self.kinds.iter().find(|k| k.kind == kind)
    }

    /// Whether any kind is generated by `generator`.
    pub fn uses_generator(&self, generator: &str) -> bool {
        self.kinds
            .iter()
            .any(|k| matches!(&k.via, KindVia::Code { generator: g, .. } if g == generator))
    }

    pub fn kind_names(&self) -> String {
        self.kinds
            .iter()
            .map(|k| k.kind.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One stored registration.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderRegistration {
    pub id: uuid::Uuid,
    /// `None`: a platform registration, offered to every workspace.
    pub tenant_id: Option<TenantId>,
    pub spec: ProviderRegistrationSpec,
    pub created_by: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

impl ProviderRegistration {
    /// `platform` or `workspace`.
    pub fn scope(&self) -> &'static str {
        if self.tenant_id.is_some() {
            "workspace"
        } else {
            "platform"
        }
    }
}

#[async_trait::async_trait]
pub trait ProviderRegistrationRepository: Send + Sync {
    /// The platform's registrations, then the workspace's own, each by name.
    async fn list(&self, tenant: &TenantId) -> Result<Vec<ProviderRegistration>, RepositoryError>;
    /// The workspace's registration of `name`, else the platform's.
    async fn get(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<ProviderRegistration>, RepositoryError>;
    /// Store the workspace's registration of `spec.name`, replacing one of
    /// that name in place.
    async fn upsert(
        &self,
        tenant: &TenantId,
        spec: &ProviderRegistrationSpec,
        actor: &str,
    ) -> Result<ProviderRegistration, RepositoryError>;
    /// Remove the workspace's own registration; a platform one is never
    /// removed here.
    async fn remove(&self, tenant: &TenantId, name: &str) -> Result<bool, RepositoryError>;
}

/// The store without a database.
#[derive(Default)]
pub struct InMemoryProviderRegistrationRepository {
    rows: parking_lot::Mutex<Vec<ProviderRegistration>>,
}

impl InMemoryProviderRegistrationRepository {
    pub fn with_platform(specs: Vec<ProviderRegistrationSpec>) -> Self {
        let now = chrono::Utc::now();
        Self {
            rows: parking_lot::Mutex::new(
                specs
                    .into_iter()
                    .map(|spec| ProviderRegistration {
                        id: uuid::Uuid::new_v4(),
                        tenant_id: None,
                        spec,
                        created_by: "platform".into(),
                        created_at: now,
                        updated_at: now,
                    })
                    .collect(),
            ),
        }
    }
}

#[async_trait::async_trait]
impl ProviderRegistrationRepository for InMemoryProviderRegistrationRepository {
    async fn list(&self, tenant: &TenantId) -> Result<Vec<ProviderRegistration>, RepositoryError> {
        let rows = self.rows.lock();
        let mut platform: Vec<_> = rows
            .iter()
            .filter(|r| r.tenant_id.is_none())
            .cloned()
            .collect();
        let mut own: Vec<_> = rows
            .iter()
            .filter(|r| r.tenant_id.as_ref() == Some(tenant))
            .cloned()
            .collect();
        platform.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        own.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        platform.extend(own);
        Ok(platform)
    }

    async fn get(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<ProviderRegistration>, RepositoryError> {
        let rows = self.rows.lock();
        let own = rows
            .iter()
            .find(|r| r.tenant_id.as_ref() == Some(tenant) && r.spec.name == name);
        let platform = || {
            rows.iter()
                .find(|r| r.tenant_id.is_none() && r.spec.name == name)
        };
        Ok(own.or_else(platform).cloned())
    }

    async fn upsert(
        &self,
        tenant: &TenantId,
        spec: &ProviderRegistrationSpec,
        actor: &str,
    ) -> Result<ProviderRegistration, RepositoryError> {
        let mut rows = self.rows.lock();
        let now = chrono::Utc::now();
        if let Some(r) = rows
            .iter_mut()
            .find(|r| r.tenant_id.as_ref() == Some(tenant) && r.spec.name == spec.name)
        {
            r.spec = spec.clone();
            r.updated_at = now;
            return Ok(r.clone());
        }
        let r = ProviderRegistration {
            id: uuid::Uuid::new_v4(),
            tenant_id: Some(tenant.clone()),
            spec: spec.clone(),
            created_by: actor.to_string(),
            created_at: now,
            updated_at: now,
        };
        rows.push(r.clone());
        Ok(r)
    }

    async fn remove(&self, tenant: &TenantId, name: &str) -> Result<bool, RepositoryError> {
        let mut rows = self.rows.lock();
        let before = rows.len();
        rows.retain(|r| !(r.tenant_id.as_ref() == Some(tenant) && r.spec.name == name));
        Ok(rows.len() != before)
    }
}

/// One resource's call, as plan and apply make it.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderCall {
    /// One call of the server's code tool; the code answers
    /// `{status, diff}`.
    Execute { tool: String, args: Value },
    /// Read by identity, then write the difference with the kind's tools.
    Converge(ToolConverge),
}

/// A `tools` kind's resource: what is read and what is written.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolConverge {
    pub read: String,
    pub create: String,
    pub update: Option<String>,
    pub delete: Option<String>,
    /// The identity fields, the read and delete tools' arguments.
    pub identity: Value,
    /// The declared fields (the resource without `id`, `kind` and
    /// `state`), the create and update tools' arguments.
    pub declared: Value,
    pub present: bool,
}

/// What a converge does once the object has been read.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolStep {
    InPlace,
    AbsentAlready,
    Create(Value),
    Update { args: Value, fields: Vec<String> },
    Delete(Value),
    Refused(String),
}

/// `have` projected onto the shape of `want`: only declared fields count,
/// so a field the provider adds is no difference.
fn project(have: Option<&Value>, want: &Value) -> Value {
    match want {
        Value::Object(w) => Value::Object(
            w.iter()
                .map(|(k, wv)| (k.clone(), project(have.and_then(|h| h.get(k)), wv)))
                .collect::<Map<_, _>>(),
        ),
        Value::Array(w) => match have.and_then(Value::as_array) {
            Some(h) => Value::Array(
                h.iter()
                    .enumerate()
                    .map(|(i, x)| match w.get(i).or_else(|| w.first()) {
                        Some(wv) => project(Some(x), wv),
                        None => x.clone(),
                    })
                    .collect(),
            ),
            None => Value::Null,
        },
        _ => have.cloned().unwrap_or(Value::Null),
    }
}

impl ToolConverge {
    pub fn decide(&self, have: Option<&Value>) -> ToolStep {
        match (have, self.present) {
            (None, false) => ToolStep::AbsentAlready,
            (Some(_), false) => match &self.delete {
                Some(_) => ToolStep::Delete(self.identity.clone()),
                None => ToolStep::Refused("its kind has no delete tool".into()),
            },
            (None, true) => ToolStep::Create(self.declared.clone()),
            (Some(have), true) => {
                let fields: Vec<String> = self
                    .declared
                    .as_object()
                    .map(|o| {
                        o.iter()
                            .filter(|(k, w)| project(have.get(k.as_str()), w) != **w)
                            .map(|(k, _)| k.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                if fields.is_empty() {
                    ToolStep::InPlace
                } else if self.update.is_none() {
                    ToolStep::Refused(format!(
                        "{} differs and its kind has no update tool",
                        fields.join(", ")
                    ))
                } else {
                    ToolStep::Update {
                        args: self.declared.clone(),
                        fields,
                    }
                }
            }
        }
    }
}

fn text_of(answer: &Value) -> Option<String> {
    let texts: Vec<&str> = answer
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect();
    Some(texts.join("\n"))
}

fn as_object(v: Value) -> Result<Option<Value>, String> {
    match v {
        Value::Null => Ok(None),
        Value::Object(o) if o.is_empty() => Ok(None),
        Value::Object(o) => Ok(Some(Value::Object(o))),
        Value::Array(mut a) => match a.len() {
            0 => Ok(None),
            1 => as_object(a.remove(0)),
            n => Err(format!("the read tool answered {n} objects; declare one")),
        },
        other => Err(format!("the read tool answered {other}, not an object")),
    }
}

/// A read tool's answer: the object, none, or a failure. A tool error is a
/// failure, never "absent", so a read that failed cannot become a create.
pub fn read_object(answer: &Value) -> Result<Option<Value>, String> {
    if answer.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(format!(
            "the read tool failed: {}",
            text_of(answer).unwrap_or_else(|| answer.to_string())
        ));
    }
    if let Some(structured) = answer.get("structuredContent") {
        return as_object(structured.clone());
    }
    if answer.get("content").is_some_and(Value::is_array) {
        let text = text_of(answer).unwrap_or_default();
        if text.trim().is_empty() {
            return Ok(None);
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|_| format!("the read tool answered text that is not JSON: {text}"))?;
        return as_object(v);
    }
    as_object(answer.clone())
}

#[cfg(test)]
#[path = "provider_registration_tests.rs"]
mod tests;
