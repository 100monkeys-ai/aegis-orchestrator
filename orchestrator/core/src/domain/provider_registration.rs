// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Provider registrations (AEGIS ADR-157 D11, the Update of 2026-12-07): a
//! provider a `ProviderState` names is a registration, not code. It names
//! the MCP server its tools are called on (a platform server of the SEAL
//! gateway, or a workspace's own server, ADR-137) and its resource kinds,
//! each mapped one of two ways:
//!
//! - `mode: tools`: the server's `read`, `create` and optional `update` and
//!   `delete` tools, with the `identity` fields that name the object, and
//!   optionally the `shape` the server's tools give it;
//!   With an `api` they are operations of a REST API that is stored at the
//!   gateway (`provider_api`), and no server is named;
//! - `mode: code`: the server's code tool (`execute`) with a generator built
//!   into the orchestrator, which turns a resource into code no model wrote.
//!
//! A registration is workspace-scoped; a platform registration (no tenant)
//! is offered to every workspace. Cloudflare's is seeded by migration 074;
//! 075, 130, 162, 197, 200, 202, 219 and 226 add kinds.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::domain::app_connection::AppRights;
use crate::domain::provider_api::ApiKind;
use crate::domain::provider_lists::{list_operations, list_problems, Find, Lists, Pages, SetRule};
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
    "zone_setting",
    "d1_database",
    "r2_bucket",
    "spectrum_application",
    "notification_policy",
    "r2_bucket_lifecycle",
    "r2_bucket_lock",
    "container_application",
    "kv_namespace",
    "kv_entry",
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
    /// The MCP server its tools are called on; empty when every kind has an
    /// `api`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server: String,
    /// The provider whose connection the calls of an `api` carry; named by a
    /// platform registration alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// What the short-lived tokens of an App's connection may do, in a plan
    /// and in an apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rights: Option<AppRights>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub kinds: Vec<KindMapping>,
}

/// One resource kind and how it reaches the server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "GivenKind")]
pub struct KindMapping {
    pub kind: String,
    #[serde(flatten)]
    pub via: KindVia,
    /// The names it was given that no kind of its mode has. They are a problem
    /// where it is stored and used, not where a stored one is only listed.
    #[serde(skip)]
    pub unknown: Vec<String>,
}

/// A kind as it is written, before its names are looked at.
#[derive(Deserialize)]
struct GivenKind {
    kind: String,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

impl TryFrom<GivenKind> for KindMapping {
    type Error = serde_json::Error;

    fn try_from(given: GivenKind) -> Result<Self, Self::Error> {
        let names: Vec<String> = given.rest.keys().cloned().collect();
        let via: KindVia = serde_json::from_value(Value::Object(given.rest))?;
        let known: &[&str] = match &via {
            KindVia::Tools { .. } => &[
                "mode",
                "api",
                "identity",
                "required",
                "slash",
                "repository",
                "repository_owner",
                "no_repository",
                "find",
                "pages",
                "whole_lists",
                "sets",
                "read",
                "create",
                "update",
                "delete",
                "shape",
            ],
            KindVia::Code { .. } => &["mode", "tool", "generator"],
        };
        Ok(Self {
            kind: given.kind,
            via,
            unknown: names
                .into_iter()
                .filter(|name| !known.contains(&name.as_str()))
                .collect(),
        })
    }
}

impl KindMapping {
    /// Every name in it that nothing reads, and every problem with how it
    /// finds its objects and reads its lists.
    pub fn list_problems(&self) -> Vec<String> {
        let mut p: Vec<String> = self
            .unknown
            .iter()
            .map(|name| format!("{name:?} is no field of a kind of this mode"))
            .collect();
        if let KindVia::Tools {
            api,
            identity,
            find,
            pages,
            whole_lists,
            sets,
            shape,
            ..
        } = &self.via
        {
            p.extend(list_problems(
                api.is_some(),
                identity,
                shape.as_deref(),
                find.as_deref(),
                pages.as_ref(),
                *whole_lists,
                sets,
            ));
        }
        p
    }
}

// A registration holds a few kinds, nearly all of them `Tools`.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum KindVia {
    /// A tool per operation.
    Tools {
        /// The REST API, stored at the gateway, whose operations `read`,
        /// `create`, `update` and `delete` are.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api: Option<uuid::Uuid>,
        identity: Vec<String>,
        /// The fields every state has to declare.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        required: Vec<String>,
        /// The fields whose value may hold a slash in an operation's path.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        slash: Vec<String>,
        /// With an App's connection: the identity field that names the one
        /// repository the object stands in, which its tokens are for alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repository: Option<String>,
        /// Said with `repository`: the identity field that names its owner. A
        /// token is asked for by the name alone, so its answer is compared.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repository_owner: Option<String>,
        /// Said in place of both: the object stands in none, and its tokens
        /// are for all that the App is installed on.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        no_repository: bool,
        /// How the object is found that the provider names by its own id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        find: Option<Box<Find>>,
        /// How the lists of `find` and `sets` are asked for page by page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pages: Option<Pages>,
        /// Said in place of `pages`: each of those lists is answered whole.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        whole_lists: bool,
        /// The fields whose entries have no order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sets: Vec<SetRule>,
        read: String,
        /// Without it, an object that is not there is a failure.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        create: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        update: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delete: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shape: Option<Box<ToolShape>>,
    },
    /// A code tool, with code a built-in generator writes.
    Code { tool: String, generator: String },
}

/// How a server's tools take and answer a kind, where that is not the
/// resource's own fields: a server whose tools serve every kind, as a
/// Kubernetes one's do, or that answers a missing object as an error. It is
/// data a workspace writes; nothing in it is code.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolShape {
    /// Fixed arguments of the read and delete tools, beside the identity.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub args: Map<String, Value>,
    /// The object as the server holds it: what is written, and what the read
    /// object is compared with. Each `{"$field": name}` in it stands for the
    /// resource's field of that name, and is left out where the resource
    /// declares none. Without it, the object is the declared fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object: Option<Value>,
    /// The one argument of the create and update tools, which takes `object`
    /// as JSON text. Without it, the object's fields are the arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_argument: Option<String>,
    /// What the structured content of a failed read holds when the object is
    /// not there, as `{"code": 404}`; of an operation, `{"status": 404}`. Any
    /// other failure stays a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absent: Option<Map<String, Value>>,
}

/// The field a `{"$field": name}` names, or `None` for any other value.
pub(super) fn placed_field(v: &Value) -> Option<&str> {
    let o = v.as_object().filter(|o| o.len() == 1)?;
    o.get("$field")?.as_str()
}

impl ToolShape {
    /// The resource fields `object` places, or `None` with no `object`.
    pub fn placed(&self) -> Option<Vec<&str>> {
        fn walk<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
            if let Some(f) = placed_field(v) {
                out.push(f);
                return;
            }
            match v {
                Value::Object(o) => o.values().for_each(|x| walk(x, out)),
                Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        walk(self.object.as_ref()?, &mut out);
        Some(out)
    }

    /// `declared` laid out as `object`; as it is with no `object`. An inner
    /// object that is empty because its fields were not declared is left out.
    pub fn lay_out(&self, declared: Value) -> Value {
        fn fill(template: &Value, declared: &Value) -> Option<Value> {
            if let Some(f) = placed_field(template) {
                return declared.get(f).cloned();
            }
            Some(match template {
                Value::Object(o) => {
                    let filled: Map<String, Value> = o
                        .iter()
                        .filter_map(|(k, v)| Some((k.clone(), fill(v, declared)?)))
                        .collect();
                    if filled.is_empty() && !o.is_empty() {
                        return None;
                    }
                    Value::Object(filled)
                }
                Value::Array(a) => {
                    Value::Array(a.iter().filter_map(|v| fill(v, declared)).collect())
                }
                other => other.clone(),
            })
        }
        match &self.object {
            Some(object) => fill(object, &declared).unwrap_or_else(|| json!({})),
            None => declared,
        }
    }

    /// Every problem with the shape of a kind named by `identity`. Whether an
    /// operation's path takes what `object` does not place is known only from
    /// its `api`, and checked with it.
    fn problems(&self, identity: &[String], by_api: bool) -> Vec<String> {
        let mut p = Vec::new();
        if identity.iter().any(|f| self.args.contains_key(f)) {
            p.push("shape.args sets a field which is an identity field".into());
        }
        if self.object.as_ref().is_some_and(|o| !o.is_object()) {
            p.push("shape.object must be a JSON object".into());
        }
        if let Some(placed) = self.placed() {
            // An object written without what names it would not be the one read.
            for f in identity
                .iter()
                .filter(|f| !by_api && !placed.contains(&f.as_str()))
            {
                p.push(format!(
                    "shape.object does not place {f}, an identity field"
                ));
            }
            for f in placed {
                if f.is_empty() || ["id", "kind", "state"].contains(&f) {
                    p.push(format!(
                        "shape.object places {f:?}, which is not a resource field"
                    ));
                }
            }
        }
        if let Some(argument) = &self.object_argument {
            if argument.is_empty() {
                p.push("shape.object_argument must name an argument".into());
            }
            if self.object.is_none() {
                p.push("shape.object_argument needs object".into());
            }
            if by_api {
                p.push("shape.object_argument is for a tool; an operation takes the object".into());
            }
        }
        let not_found = json!({ "status": 404 });
        if by_api
            && self
                .absent
                .as_ref()
                .is_some_and(|absent| Some(absent) != not_found.as_object())
        {
            p.push("shape.absent of an operation can only be {\"status\": 404}".into());
        }
        // An empty one would match every failure, and a failed read must not
        // become a create.
        if self.absent.as_ref().is_some_and(Map::is_empty) {
            p.push("shape.absent must name at least one field".into());
        }
        p
    }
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

/// An `operationId` of an API's text.
fn operation_ok(operation: &str) -> bool {
    !operation.is_empty()
        && operation.len() <= 200
        && operation
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
}

impl ProviderRegistrationSpec {
    /// Every problem with the registration, or none: each names the place and
    /// what belongs there, not what stands there.
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if !name_ok(&self.name) {
            p.push(
                "name must be 1-63 lowercase letters, digits, '-' or '.', starting with a letter or digit"
                    .into(),
            );
        }
        if let Some(connection) = &self.connection {
            if !server_ok(connection) {
                p.push(
                    "connection must name a provider: lowercase letters, digits, '-' or '_'".into(),
                );
            }
            if self.kinds.iter().all(|k| k.api().is_none()) {
                p.push("connection is used only by a kind with an api".into());
            }
        }
        p.extend(self.rights_problems());
        p.extend(self.repository_problems());
        if !server_ok(&self.server) && (self.uses_server() || !self.server.is_empty()) {
            p.push("server must name an MCP server: lowercase letters, digits, '-' or '_'".into());
        }
        if self.kinds.is_empty() {
            p.push("kinds must map at least one kind".into());
        }
        let mut seen = std::collections::HashSet::new();
        for (i, k) in self.kinds.iter().enumerate() {
            let at = format!("kinds[{i}]");
            if !kind_ok(&k.kind) {
                p.push(format!(
                    "{at}: kind must be lowercase letters, digits or '_', starting with a letter"
                ));
            }
            if !seen.insert(k.kind.clone()) {
                p.push(format!("{at}: kind is an earlier entry's; name each once"));
            }
            let by_api = k.api().is_some();
            let mut tool = |role: &str, t: &str| {
                if by_api {
                    if !operation_ok(t) {
                        p.push(format!(
                            "{at}: the {role} operation must be an operationId of the api"
                        ));
                    }
                } else if !tool_ok(t) {
                    p.push(format!(
                        "{at}: the {role} tool must be a tool name on the server, without the server's prefix"
                    ));
                }
            };
            match &k.via {
                KindVia::Code { tool: t, generator } => {
                    tool("code", t);
                    match CODE_GENERATORS.iter().find(|(g, _)| g == generator) {
                        None => p.push(format!(
                            "{at}: generator must be one of {}",
                            CODE_GENERATORS
                                .iter()
                                .map(|(g, _)| *g)
                                .collect::<Vec<_>>()
                                .join(", ")
                        )),
                        Some((_, kinds)) if !kinds.contains(&k.kind.as_str()) => p.push(format!(
                            "{at}: {generator} does not generate this kind; it generates {}",
                            kinds.join(", ")
                        )),
                        Some(_) => {}
                    }
                }
                KindVia::Tools {
                    identity,
                    required,
                    slash,
                    find,
                    sets,
                    read,
                    create,
                    update,
                    delete,
                    shape,
                    ..
                } => {
                    tool("read", read);
                    for operation in list_operations(find.as_deref(), sets) {
                        tool(operation.role, operation.id);
                    }
                    if let Some(t) = create {
                        tool("create", t);
                    }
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
                    let placed = shape.as_ref().and_then(|s| s.placed());
                    for f in required {
                        let has_a_place = identity.contains(f)
                            || sets.iter().any(|set| &set.field == f)
                            || placed.as_ref().is_none_or(|p| p.contains(&f.as_str()));
                        if ["", "id", "kind", "state"].contains(&f.as_str()) || !has_a_place {
                            p.push(format!(
                                "{at}: required field {f:?} is not a field of its kind"
                            ));
                        }
                    }
                    for f in slash {
                        let given = identity.contains(f)
                            || shape.as_ref().is_some_and(|s| s.args.contains_key(f));
                        if !by_api || !given {
                            p.push(format!(
                                "{at}: slash {f:?} must be an identity field or a fixed argument of a kind with an api"
                            ));
                        }
                    }
                    if let Some(shape) = shape {
                        p.extend(
                            shape
                                .problems(identity, by_api)
                                .into_iter()
                                .map(|problem| format!("{at}: {problem}")),
                        );
                    }
                }
            }
            let of_lists = k.list_problems().into_iter();
            p.extend(of_lists.map(|problem| format!("{at}: {problem}")));
        }
        p.extend(self.reads_that_write());
        p
    }

    /// Every `read` tool that a kind also names to create, update or delete:
    /// a plan calls `read`, and changes nothing.
    pub fn reads_that_write(&self) -> Vec<String> {
        // Two APIs may use one name for different operations.
        let tools = |k: &KindMapping| match &k.via {
            KindVia::Tools {
                api,
                find,
                sets,
                read,
                create,
                update,
                delete,
                ..
            } => {
                let mut reads = vec![(*api, read.clone())];
                let mut writes: Vec<_> = [create, update, delete]
                    .into_iter()
                    .flatten()
                    .map(|t| (*api, t.clone()))
                    .collect();
                for operation in list_operations(find.as_deref(), sets) {
                    let all = if operation.writes {
                        &mut writes
                    } else {
                        &mut reads
                    };
                    all.push((*api, operation.id.to_string()));
                }
                Some((reads, writes))
            }
            KindVia::Code { .. } => None,
        };
        let writes: std::collections::HashSet<(Option<uuid::Uuid>, String)> = self
            .kinds
            .iter()
            .filter_map(tools)
            .flat_map(|(_, writes)| writes)
            .collect();
        self.kinds
            .iter()
            .enumerate()
            .filter_map(|(i, k)| Some((i, tools(k)?.0)))
            .flat_map(|(i, reads)| reads.into_iter().map(move |read| (i, read)))
            .filter(|(_, read)| writes.contains(read))
            .map(|(i, _)| {
                format!(
                    "kinds[{i}]: the read tool also creates, updates or deletes, so it is no read"
                )
            })
            .collect()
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

/// The version of a registration that a stored state goes through (ADR-157
/// M11): a later version of it changes nothing the state does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RegistrationPin {
    pub id: uuid::Uuid,
    pub version: i32,
    pub sha256: String,
}

/// One version of a stored registration.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderRegistration {
    pub id: uuid::Uuid,
    /// `None`: a platform registration, offered to every workspace.
    pub tenant_id: Option<TenantId>,
    pub spec: ProviderRegistrationSpec,
    /// 1 when it was stored first, one more with each replacement.
    pub version: i32,
    /// The digest of what it maps, as its store makes it from what is stored.
    pub sha256: String,
    /// Who stored the name first; a replacement keeps them.
    pub created_by: String,
    /// Who wrote it last; `None` when that is not known.
    pub updated_by: Option<String>,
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

    /// What a state stored through this version keeps of it.
    pub fn pin(&self) -> RegistrationPin {
        RegistrationPin {
            id: self.id,
            version: self.version,
            sha256: self.sha256.clone(),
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
    /// The version `version` of the registration `id`, where that is still
    /// registered and is the workspace's own or the platform's.
    async fn get_version(
        &self,
        tenant: &TenantId,
        id: uuid::Uuid,
        version: i32,
    ) -> Result<Option<ProviderRegistration>, RepositoryError>;
    /// Store the workspace's registration of `spec.name`, in place of one of
    /// that name and as its next version. The earlier versions are kept.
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
    /// Every version of each, in the order they were stored.
    versions: parking_lot::Mutex<Vec<ProviderRegistration>>,
}

/// The digest the store without a database makes of what `spec` maps.
fn mapping_sha256(spec: &ProviderRegistrationSpec) -> String {
    let maps = json!([
        spec.name,
        spec.server,
        spec.connection,
        spec.rights,
        spec.kinds
    ]);
    crate::domain::run_tree::sha256_hex(maps.to_string().as_bytes())
}

impl InMemoryProviderRegistrationRepository {
    pub fn with_platform(specs: Vec<ProviderRegistrationSpec>) -> Self {
        let now = chrono::Utc::now();
        let rows: Vec<ProviderRegistration> = specs
            .into_iter()
            .map(|spec| ProviderRegistration {
                id: uuid::Uuid::new_v4(),
                tenant_id: None,
                version: 1,
                sha256: mapping_sha256(&spec),
                spec,
                created_by: "platform".into(),
                updated_by: Some("platform".into()),
                created_at: now,
                updated_at: now,
            })
            .collect();
        Self {
            versions: parking_lot::Mutex::new(rows.clone()),
            rows: parking_lot::Mutex::new(rows),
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

    async fn get_version(
        &self,
        tenant: &TenantId,
        id: uuid::Uuid,
        version: i32,
    ) -> Result<Option<ProviderRegistration>, RepositoryError> {
        if !self.rows.lock().iter().any(|r| r.id == id) {
            return Ok(None);
        }
        let versions = self.versions.lock();
        let found = versions.iter().find(|r| {
            r.id == id
                && r.version == version
                && r.tenant_id.as_ref().is_none_or(|owner| owner == tenant)
        });
        Ok(found.cloned())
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
            r.version += 1;
            r.sha256 = mapping_sha256(spec);
            r.updated_by = Some(actor.to_string());
            r.updated_at = now;
            self.versions.lock().push(r.clone());
            return Ok(r.clone());
        }
        let r = ProviderRegistration {
            id: uuid::Uuid::new_v4(),
            tenant_id: Some(tenant.clone()),
            spec: spec.clone(),
            version: 1,
            sha256: mapping_sha256(spec),
            created_by: actor.to_string(),
            updated_by: Some(actor.to_string()),
            created_at: now,
            updated_at: now,
        };
        self.versions.lock().push(r.clone());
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
    /// `{status, diff}`, with `object` or `differs` and `equal` beside them
    /// (`Found::answered`).
    Execute { tool: String, args: Value },
    /// Read by identity, then write the difference with the kind's tools.
    Converge(ToolConverge),
    /// Nothing is called: a plan of a version not approved, through a
    /// registration of the workspace's own. The words are the plan's answer.
    NotChecked(String),
}

impl ProviderCall {
    /// Whether it calls the operations of a stored API, not a server's tools.
    pub fn on_api(&self) -> bool {
        matches!(self, Self::Converge(c) if c.api.is_some())
    }

    /// Whether it carries a token for every repository an App is installed on.
    pub fn for_every_repository(&self) -> bool {
        matches!(self, Self::Converge(c) if c.api.as_ref().is_some_and(|api| api.for_every_repository()))
    }

    /// This call as a plan answers it without making it.
    pub fn not_checked(&self) -> Self {
        let would = match self {
            Self::Execute { tool, .. } => format!("call {tool}"),
            Self::Converge(c) => {
                let mut writes: Vec<&str> = [&c.create, &c.update, &c.delete]
                    .into_iter()
                    .filter_map(|tool| tool.as_deref())
                    .collect();
                writes.extend(c.lists.sets.iter().filter_map(|s| s.rule.write.as_deref()));
                let writes = writes.join(" or ");
                let may_drop = if c.api.is_some() && c.present && c.update.is_some() {
                    "; its write may drop fields that the state does not declare, and nobody has looked which"
                } else {
                    ""
                };
                format!(
                    "read it with {}, then call {writes} if it differs{may_drop}",
                    c.read
                )
            }
            Self::NotChecked(_) => return self.clone(),
        };
        Self::NotChecked(format!(
            "{}; an apply would {would}",
            crate::domain::host_state::NOT_CHECKED
        ))
    }
}

/// The digest of what `calls` reach on `server`: each resource's tools and
/// the identity they are given. A plan's and an apply's of one version are
/// the same while its registration is; what is written is the version's own.
/// Of a stored API's operations it holds everything the kind registers.
pub fn calls_sha256(server: &str, calls: &[(String, ProviderCall)]) -> String {
    let tools: Vec<Value> = calls
        .iter()
        .map(|(id, call)| match call {
            ProviderCall::Execute { tool, .. } => json!([id, tool]),
            ProviderCall::Converge(c) => match &c.api {
                Some(api) => json!([id, api.covered(), c.identity]),
                None => json!([id, c.read, c.create, c.update, c.delete, c.identity]),
            },
            ProviderCall::NotChecked(_) => json!([id]),
        })
        .collect();
    crate::domain::run_tree::sha256_hex(json!([server, tools]).to_string().as_bytes())
}

/// A `tools` kind's resource: what is read and what is written.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolConverge {
    /// The stored API whose operations the four below are; `None`, they are
    /// tools of the registration's server.
    pub api: Option<Box<ApiKind>>,
    /// The names in the path the object was read by, which are no fields of it.
    pub addressed: Vec<String>,
    /// How it is found, and which of its fields are sets.
    pub lists: Box<Lists>,
    pub read: String,
    pub create: Option<String>,
    pub update: Option<String>,
    pub delete: Option<String>,
    /// The identity fields and the shape's fixed arguments, the read and
    /// delete tools' arguments.
    pub identity: Value,
    /// The declared fields (the resource without `id`, `kind` and `state`),
    /// laid out as the shape's object: what is compared and written.
    pub declared: Value,
    /// The create and update tools' one argument taking `declared` as JSON
    /// text; `None`, its fields are their arguments.
    pub object_argument: Option<String>,
    /// What a failed read answers for an absent object.
    pub absent: Option<Box<Map<String, Value>>>,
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
pub(super) fn project(have: Option<&Value>, want: &Value) -> Value {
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

/// The most fields a report names, and the most characters of a value.
const TOLD_MAX: usize = 100;
const VALUE_MAX: usize = 200;

/// What a look at a provider's object found: the entries of a report's
/// `changes`, as a host's report has them, and the declared fields that are
/// equal. Only declared fields are told.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Found {
    pub changes: Vec<Value>,
    pub equal: Vec<String>,
}

impl Found {
    fn whole(change: &str) -> Self {
        Self {
            changes: vec![json!({ "what": "object", "change": change })],
            equal: Vec::new(),
        }
    }

    /// What a `code` kind's answer says of it: `object`, added or removed, or
    /// `differs`, each field by name, and `equal`. Values are answered only for
    /// what is a setting and no secret: a DNS record, a zone's setting, a
    /// container application's limit and a KV entry.
    pub fn answered(answer: &Value) -> Self {
        if let Some(change @ ("added" | "removed")) = answer.get("object").and_then(Value::as_str) {
            return Self::whole(change);
        }
        let list = |key: &str| {
            answer
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        };
        let mut found = Self::default();
        for field in list("differs") {
            let Some(name) = field.get("name").and_then(Value::as_str) else {
                continue;
            };
            if field.get("from").is_none() && field.get("to").is_none() {
                found.tell(json!({ "what": "field", "name": name, "change": "changed" }));
            } else {
                found.values(name, &field["from"], &field["to"]);
            }
        }
        found.equal = list("equal")
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        found
    }

    fn tell(&mut self, change: Value) {
        if self.changes.len() < TOLD_MAX {
            self.changes.push(change);
        }
    }

    /// Tell both values of `name`, or neither where one may be a secret.
    fn values(&mut self, name: &str, from: &Value, to: &Value) {
        let mut change = json!({ "what": "field", "name": name, "change": "changed" });
        if names_a_secret(name) || holds_a_secret(from) || holds_a_secret(to) {
            change["secret"] = json!(true);
        } else {
            for (side, value) in [("from", from), ("to", to)] {
                if !value.is_null() {
                    change[side] = json!(shown(value));
                }
            }
        }
        self.tell(change);
    }

    /// Name what differs in `name`, inside an object field by field.
    fn names(&mut self, name: &str, from: &Value, to: &Value) {
        if from == to {
            return;
        }
        let (Value::Object(have), Value::Object(want)) = (from, to) else {
            return self.tell(json!({ "what": "field", "name": name, "change": "changed" }));
        };
        for (key, to) in want {
            let from = have.get(key).unwrap_or(&Value::Null);
            self.names(&format!("{name}.{key}"), from, to);
        }
    }
}

fn shown(value: &Value) -> String {
    let text = value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string);
    if text.chars().nth(VALUE_MAX).is_none() {
        return text;
    }
    text.chars().take(VALUE_MAX).chain(['…']).collect()
}

/// A field whose name says that its value may be a secret.
fn names_a_secret(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let words = [
        "secret",
        "token",
        "passw",
        "credential",
        "key",
        "auth",
        "cookie",
        "header",
        "binding",
    ];
    words.iter().any(|word| name.contains(word))
}

fn holds_a_secret(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains("PRIVATE KEY"),
        Value::Array(items) => items.iter().any(holds_a_secret),
        Value::Object(fields) => fields
            .iter()
            .any(|(name, field)| names_a_secret(name) || holds_a_secret(field)),
        _ => false,
    }
}

impl ToolConverge {
    /// The fields in which the object read, `have`, and the declared one
    /// differ, by name: nobody approves a plan, and a value may be private.
    pub fn found(&self, have: Option<&Value>) -> Found {
        let have = match (have, self.present) {
            (None, false) => return Found::default(),
            (Some(_), false) => return Found::whole("removed"),
            (None, true) => return Found::whole("added"),
            (Some(have), true) => have,
        };
        let mut found = Found::default();
        let declared = self.declared.as_object().into_iter().flatten();
        for (name, want) in declared.filter(|(name, want)| !self.is_its_address(name, want)) {
            let from = project(have.get(name.as_str()), want);
            if from == *want {
                found.equal.push(name.clone());
            } else {
                found.names(name, &from, want);
            }
        }
        found
    }

    /// The read tool's answer, as `read_object`, but none for a failure that
    /// is the registration's own sign of an absent object.
    pub fn read_answer(&self, answer: &Value) -> Result<Option<Value>, String> {
        let failed = answer.get("isError").and_then(Value::as_bool) == Some(true);
        if let (true, Some(absent)) = (failed, &self.absent) {
            let want = Value::Object((**absent).clone());
            if project(answer.get("structuredContent"), &want) == want {
                return Ok(None);
            }
        }
        read_object(answer)
    }

    fn write_args(&self) -> Value {
        match &self.object_argument {
            Some(argument) => json!({ argument: self.declared.to_string() }),
            None => self.declared.clone(),
        }
    }

    /// Whether `field`, declared as `value`, only says where the object is.
    pub(super) fn is_its_address(&self, field: &str, value: &Value) -> bool {
        self.addressed.iter().any(|name| name == field) && self.identity.get(field) == Some(value)
    }

    pub fn decide(&self, have: Option<&Value>) -> ToolStep {
        match (have, self.present) {
            (None, false) => ToolStep::AbsentAlready,
            (Some(_), false) => match &self.delete {
                Some(_) => ToolStep::Delete(self.identity.clone()),
                None => ToolStep::Refused("its kind has no delete tool".into()),
            },
            (None, true) if self.create.is_none() => {
                ToolStep::Refused("it is not there, and its kind has no create tool".into())
            }
            (None, true) => ToolStep::Create(self.write_args()),
            (Some(have), true) => {
                let fields: Vec<String> = self
                    .declared
                    .as_object()
                    .map(|o| {
                        o.iter()
                            .filter(|(k, w)| !self.is_its_address(k, w))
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
                        args: self.write_args(),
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
