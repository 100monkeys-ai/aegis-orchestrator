// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Provider state (ADR-157 D11): a tenant's declared state for objects at a
//! provider, the sibling of [`crate::domain::host_state`]. Its first provider
//! is Cloudflare, reached through Cloudflare's own MCP server on the SEAL
//! gateway, so planning and applying are tool calls made as the run's person
//! with the binding the run chose.
//!
//! ```yaml
//! apiVersion: 100monkeys.ai/v1
//! kind: ProviderState
//! metadata:
//!   name: zaru-dns
//! spec:
//!   provider: cloudflare
//!   resources:
//!     - id: api
//!       kind: dns_record
//!       zone: myzaru.com
//!       type: CNAME
//!       name: api.myzaru.com
//!       content: lb.myzaru.com
//!       proxied: true
//! ```
//!
//! `spec.provider` names a provider registration of the state's workspace
//! ([`crate::domain::provider_registration`]): the MCP server its calls go
//! to and how each resource kind reaches it. A `code` kind becomes one call
//! of the server's code tool (Cloudflare's `execute`) whose code is
//! generated here, never written by a model: the code reads the object,
//! compares it with the declared one and, when applying, writes only the
//! difference, and every declared value is embedded as a JSON literal, so
//! no value is ever read as code. A `tools` kind is read by its identity
//! and converged with the server's own create, update and delete tools.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::domain::bucket_lifecycle::BucketLifecycle;
use crate::domain::bucket_lock::BucketLock;
use crate::domain::kv_entry::KvEntry;
use crate::domain::manifest_reading::{self, Field, Holds, Shape};
use crate::domain::provider_api::ApiKind;
use crate::domain::provider_lists::{take_sets, unordered, DeclaredSet, Lists, SetRule};
use crate::domain::provider_registration::{
    KindVia, ProviderCall, ProviderRegistrationSpec, RegistrationPin, ToolConverge, ToolShape,
};

/// DNS record types a `dns_record` may declare.
const DNS_TYPES: &[&str] = &["A", "AAAA", "CNAME", "TXT", "MX", "NS", "SRV", "CAA"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderStateManifest {
    #[serde(rename = "apiVersion")]
    pub api_version: String,
    pub kind: String,
    pub metadata: ProviderStateMetadata,
    pub spec: ProviderStateSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderStateMetadata {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderStateSpec {
    /// The name of a provider registration of the state's workspace.
    pub provider: String,
    /// The Cloudflare account, for a user token that reaches several; an
    /// account token names its own. Taken only by a provider whose kinds the
    /// `cloudflare` generator writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// The ordered resources; each a JSON object with an `id` and a `kind`.
    pub resources: Vec<Value>,
}

/// What a provider state's manifest holds, for the refusal of one that does
/// not.
const SHAPE: Shape = Shape {
    fields: &[
        Field::needed("apiVersion", Holds::Text),
        Field::needed("kind", Holds::Text),
        Field::needed("metadata", Holds::Fields(METADATA)),
        Field::needed("spec", Holds::Fields(SPEC)),
    ],
    closed: false,
};

const METADATA: &[Field] = &[
    Field::needed("name", Holds::Text),
    Field::optional("description", Holds::Text),
];

const SPEC: &[Field] = &[
    Field::needed("provider", Holds::Text),
    Field::optional("account_id", Holds::Text),
    Field::needed("resources", Holds::List),
];

fn str_field<'a>(r: &'a Value, k: &str) -> Option<&'a str> {
    r.get(k).and_then(Value::as_str)
}

impl ProviderStateManifest {
    /// Read a manifest without validating it, through JSON values as a host
    /// state is.
    pub fn from_yaml(yaml: &str) -> Result<Self, String> {
        manifest_reading::read(yaml, &SHAPE)
    }

    /// Parse and validate against the registration `spec.provider` names
    /// (`None`: the workspace registers no provider of that name),
    /// reporting every problem.
    pub fn parse(
        yaml: &str,
        provider: Option<&ProviderRegistrationSpec>,
    ) -> Result<Self, Vec<String>> {
        let manifest = Self::from_yaml(yaml).map_err(|e| vec![e])?;
        let problems = manifest.problems(provider);
        if problems.is_empty() {
            Ok(manifest)
        } else {
            Err(problems)
        }
    }

    pub fn problems(&self, provider: Option<&ProviderRegistrationSpec>) -> Vec<String> {
        let mut p = Vec::new();
        if self.api_version != "100monkeys.ai/v1" {
            p.push("apiVersion must be 100monkeys.ai/v1".into());
        }
        if self.kind != "ProviderState" {
            p.push("kind must be ProviderState".into());
        }
        let name = &self.metadata.name;
        let name_ok = !name.is_empty()
            && name.len() <= 63
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.');
        if !name_ok {
            p.push("metadata.name must be 1-63 lowercase letters, digits, '-' or '.', starting with a letter or digit".into());
        }
        let provider = match provider {
            Some(r) if r.name == self.spec.provider => Some(r),
            _ => {
                p.push("spec.provider must name a provider registered in this workspace".into());
                None
            }
        };
        if let Some(account) = &self.spec.account_id {
            if provider.is_some_and(|r| !r.uses_generator("cloudflare")) {
                p.push("spec.account_id is taken only by a Cloudflare provider".into());
            } else if account.len() != 32 || !account.chars().all(|c| c.is_ascii_hexdigit()) {
                p.push("spec.account_id must be a 32-character Cloudflare account id".into());
            }
        }
        p.extend(crate::domain::platform_values::problems(
            &self.spec.resources,
        ));
        if self.spec.resources.is_empty() {
            p.push("spec.resources must name at least one resource".into());
        }
        let mut seen = std::collections::HashMap::<String, usize>::new();
        for (i, r) in self.spec.resources.iter().enumerate() {
            let at = format!("spec.resources[{i}]");
            match str_field(r, "id") {
                Some(id) if !id.is_empty() => {
                    if let Some(first) = seen.get(id) {
                        p.push(format!(
                            "{at}: duplicate id, which spec.resources[{first}] has too"
                        ));
                    } else {
                        seen.insert(id.to_string(), i);
                    }
                }
                _ => p.push(format!("{at} needs an id")),
            }
            let Some(provider) = provider else {
                continue;
            };
            let kind = str_field(r, "kind").unwrap_or("");
            let Some(mapping) = provider.kind(kind) else {
                p.push(format!(
                    "{at}: kind must be one of {}",
                    provider.kind_names()
                ));
                continue;
            };
            let checked = match &mapping.via {
                KindVia::Code { generator, .. } => {
                    generate(generator, kind, r, &self.spec, true).map(|_| ())
                }
                KindVia::Tools {
                    identity,
                    required,
                    sets,
                    delete,
                    shape,
                    ..
                } => tools_resource(r, identity, shape.as_deref(), sets).and_then(|resource| {
                    let present = resource.present;
                    // One that is to be removed is only named.
                    let missing = required.iter().find(|f| present && r.get(f).is_none());
                    if let Some(f) = missing {
                        Err(format!("needs {f}, which its kind requires in every state"))
                    } else if !present && delete.is_none() {
                        Err(
                            "state: absent needs a delete tool, and its kind has no delete tool"
                                .into(),
                        )
                    } else {
                        Ok(())
                    }
                }),
            };
            if let Err(problem) = checked {
                p.push(format!("{at} ({kind}): {problem}"));
            }
        }
        p
    }

    /// One call per resource, in order, `(id, call)`, each kind resolved
    /// through `provider`. `check` plans: nothing is written. A resource
    /// that does not validate against `provider` is left out, so callers
    /// validate first.
    pub fn calls(
        &self,
        provider: &ProviderRegistrationSpec,
        check: bool,
    ) -> Vec<(String, ProviderCall)> {
        self.spec
            .resources
            .iter()
            .filter_map(|r| {
                let id = str_field(r, "id")?.to_string();
                let kind = str_field(r, "kind")?;
                let mapping = provider.kind(kind)?;
                let call = match &mapping.via {
                    KindVia::Code { tool, generator } => {
                        let code = generate(generator, kind, r, &self.spec, check).ok()?;
                        let mut args = json!({ "code": code });
                        if let Some(account) = &self.spec.account_id {
                            args["account_id"] = Value::String(account.clone());
                        }
                        ProviderCall::Execute {
                            tool: tool.clone(),
                            args,
                        }
                    }
                    KindVia::Tools {
                        identity,
                        find,
                        pages,
                        sets,
                        read,
                        create,
                        update,
                        delete,
                        shape,
                        ..
                    } => {
                        let ToolsResource {
                            identity,
                            declared,
                            sets: declared_sets,
                            present,
                        } = tools_resource(r, identity, shape.as_deref(), sets).ok()?;
                        let lists = Box::new(Lists {
                            find: find.as_deref().cloned(),
                            pages: pages.clone(),
                            unordered: unordered(sets, shape.as_deref()),
                            sets: declared_sets,
                        });
                        let shape = shape.as_deref().cloned().unwrap_or_default();
                        ProviderCall::Converge(ToolConverge {
                            api: ApiKind::of(provider, mapping).map(Box::new),
                            addressed: Vec::new(),
                            lists,
                            read: read.clone(),
                            create: create.clone(),
                            update: update.clone(),
                            delete: delete.clone(),
                            identity,
                            declared,
                            object_argument: shape.object_argument,
                            absent: shape.absent.map(Box::new),
                            present,
                        })
                    }
                };
                Some((id, call))
            })
            .collect()
    }
}

/// The code a built-in generator writes for one resource.
fn generate(
    generator: &str,
    kind: &str,
    r: &Value,
    spec: &ProviderStateSpec,
    check: bool,
) -> Result<String, String> {
    match (generator, kind) {
        ("cloudflare", "dns_record") => Ok(DnsRecord::from_resource(r)?.code(check)),
        ("cloudflare", "lb_monitor" | "lb_pool" | "load_balancer" | "notification_policy") => {
            Ok(ApiObject::from_resource(r, spec)?.code(check))
        }
        (
            "cloudflare",
            "worker_route"
            | "worker_domain"
            | "worker_settings"
            | "pages_project"
            | "pages_domain"
            | "zone_setting"
            | "d1_database"
            | "r2_bucket"
            | "spectrum_application"
            | "container_application"
            | "kv_namespace",
        ) => Ok(CfObject::from_resource(r, spec)?.code(check)),
        ("cloudflare", "r2_bucket_lifecycle") => {
            Ok(BucketLifecycle::from_resource(r, spec)?.code(check))
        }
        ("cloudflare", "r2_bucket_lock") => Ok(BucketLock::from_resource(r, spec)?.code(check)),
        ("cloudflare", "kv_entry") => Ok(KvEntry::from_resource(r, spec)?.code(check)),
        _ => Err(format!(
            "generator {generator:?} does not generate {kind:?}"
        )),
    }
}

/// A resource of a `tools` kind.
struct ToolsResource {
    /// Its identity fields with the shape's fixed arguments.
    identity: Value,
    /// Its declared fields (without `id`, `kind` and `state`), laid out as
    /// the shape says.
    declared: Value,
    /// The declared sets that have calls of their own.
    sets: Vec<DeclaredSet>,
    /// Whether it is to be there.
    present: bool,
}

fn tools_resource(
    r: &Value,
    identity: &[String],
    shape: Option<&ToolShape>,
    sets: &[SetRule],
) -> Result<ToolsResource, String> {
    let mut ident = shape.map(|s| s.args.clone()).unwrap_or_default();
    for f in identity {
        match r.get(f) {
            Some(v @ (Value::String(_) | Value::Number(_))) => {
                ident.insert(f.clone(), v.clone());
            }
            _ => return Err(format!("needs {f}, a string or number naming the object")),
        }
    }
    let present = str_field(r, "state") != Some("absent");
    let mut declared = r.as_object().cloned().unwrap_or_default();
    for k in ["id", "kind", "state"] {
        declared.remove(k);
    }
    let sets = take_sets(sets, &mut declared)?;
    let mut declared = Value::Object(declared);
    if let Some(shape) = shape {
        // A field with no place would be dropped in silence. One that names
        // the object has its place in what the object is called by.
        if let (Some(placed), Some(fields)) = (shape.placed(), declared.as_object()) {
            let mut names = fields.keys().filter(|f| !identity.contains(*f));
            if names.any(|f| !placed.contains(&f.as_str())) {
                return Err(format!(
                    "has a field its kind does not take; it takes {}",
                    placed.join(", ")
                ));
            }
        }
        declared = shape.lay_out(declared);
    }
    Ok(ToolsResource {
        identity: Value::Object(ident),
        declared,
        sets,
        present,
    })
}

/// The health changes a `notification_policy` tells of, and whose they are
/// (Cloudflare's "Health monitor notifications").
const POLICY_HEALTH: &[&str] = &["Unhealthy", "Healthy"];
const POLICY_SOURCES: &[&str] = &["pool", "origin"];

/// The body of a `notification_policy` that is to be present: its
/// `filters.pools`, ids of this state's pools or names of others (`{ name }`),
/// becomes `filters.pool_id`. A filter or a mechanism the kind does not have
/// is refused, since a policy with a wrong one would send nothing and say
/// nothing.
fn policy_body(r: &Value, mut body: Value, spec: &ProviderStateSpec) -> Result<Value, String> {
    if str_field(r, "alert_type") != Some("load_balancing_health_alert") {
        return Err("alert_type must be load_balancing_health_alert".into());
    }
    let filters = r.get("filters").and_then(Value::as_object);
    let filters = filters.ok_or("needs filters: pools, new_health and event_source")?;
    if filters
        .keys()
        .any(|k| !["pools", "new_health", "event_source"].contains(&k.as_str()))
    {
        return Err("filters has pools, new_health and event_source, and no other field".into());
    }
    let list = |field: &str| {
        filters
            .get(field)
            .and_then(Value::as_array)
            .filter(|l| !l.is_empty())
    };
    let pools = list("pools").ok_or("needs filters.pools, the pools it is about")?;
    let pools = pools
        .iter()
        .map(|p| {
            if let Some(id) = p.as_str() {
                return reference(spec, "filters.pools", id, "lb_pool");
            }
            let name = p.as_object().filter(|o| o.len() == 1);
            let name = name.and_then(|o| o.get("name")).and_then(Value::as_str);
            let name = name.ok_or(
                "filters.pools names a pool of this state by id, or another as { name: … }",
            )?;
            Ok(json!({ "$ref": {
                "collection": "load_balancers/pools", "name_field": "name", "name": name,
            } }))
        })
        .collect::<Result<Vec<Value>, String>>()?;
    for (field, words) in [
        ("new_health", POLICY_HEALTH),
        ("event_source", POLICY_SOURCES),
    ] {
        let known = |l: &Vec<Value>| {
            l.iter()
                .all(|w| w.as_str().is_some_and(|w| words.contains(&w)))
        };
        if !list(field).is_some_and(known) {
            return Err(format!(
                "filters.{field} must name one or more of {}",
                words.join(", ")
            ));
        }
    }
    let mechanisms = r.get("mechanisms").and_then(Value::as_object);
    let addresses = mechanisms
        .filter(|m| m.len() == 1)
        .and_then(|m| m.get("email"))
        .and_then(Value::as_array);
    if !addresses.is_some_and(|a| {
        !a.is_empty()
            && a.iter()
                .all(|to| str_field(to, "id").is_some_and(|id| !id.is_empty()))
    }) {
        return Err("needs mechanisms.email alone, a list of { id: the address }".into());
    }
    body["filters"] = json!({
        "pool_id": pools,
        "new_health": filters["new_health"],
        "event_source": filters["event_source"],
    });
    if body.get("enabled").is_none() {
        body["enabled"] = json!(true);
    }
    Ok(body)
}

/// A Cloudflare Load Balancing object a state declares (`lb_monitor`,
/// `lb_pool`, `load_balancer`), or the `notification_policy` about its
/// pools, found at its collection by its name field.
/// A reference to another resource of the state (a pool's `monitor`, a load
/// balancer's pools) names that resource's `id`; the generated code finds
/// the referenced object by its name and uses its Cloudflare id. Only the
/// declared fields are compared; a change writes the whole declared object.
#[derive(Debug, Clone, PartialEq)]
pub struct ApiObject {
    /// `account` or `zone`.
    scope: &'static str,
    account: String,
    zone: Option<String>,
    collection: &'static str,
    name_field: &'static str,
    name: String,
    /// The declared object; references are `{"$ref": {collection,
    /// name_field, name}}`.
    body: Value,
    present: bool,
}

/// The account's notification policies.
const POLICIES: &str = "alerting/v3/policies";

/// The object `id` names, which `field` refers to as a `want_kind`.
fn reference(
    spec: &ProviderStateSpec,
    field: &str,
    id: &str,
    want_kind: &str,
) -> Result<Value, String> {
    let target = spec
        .resources
        .iter()
        .find(|r| str_field(r, "id") == Some(id))
        .filter(|r| str_field(r, "kind") == Some(want_kind))
        .ok_or_else(|| format!("{field} must be the id of a {want_kind} of this state"))?;
    let (collection, name_field) = match want_kind {
        "lb_monitor" => ("load_balancers/monitors", "description"),
        _ => ("load_balancers/pools", "name"),
    };
    let name = str_field(target, name_field)
        .ok_or_else(|| format!("{field} refers to a {want_kind} that has no {name_field}"))?;
    Ok(json!({ "$ref": { "collection": collection, "name_field": name_field, "name": name } }))
}

impl ApiObject {
    pub fn from_resource(r: &Value, spec: &ProviderStateSpec) -> Result<Self, String> {
        let kind = str_field(r, "kind").unwrap_or("");
        let Some(account) = spec.account_id.clone() else {
            return Err(
                "needs spec.account_id: Load Balancing objects and notification policies belong to an account"
                    .into(),
            );
        };
        let present = str_field(r, "state") != Some("absent");
        let mut body = r.clone();
        if let Some(o) = body.as_object_mut() {
            for k in ["id", "kind", "state", "zone"] {
                o.remove(k);
            }
        }
        let (scope, collection, name_field) = match kind {
            "lb_monitor" => ("account", "load_balancers/monitors", "description"),
            "lb_pool" => ("account", "load_balancers/pools", "name"),
            "load_balancer" => ("zone", "load_balancers", "name"),
            "notification_policy" => ("account", POLICIES, "name"),
            _ => return Err("kind must be a Load Balancing object".into()),
        };
        let name = str_field(r, name_field)
            .ok_or_else(|| format!("needs {name_field}, its name at Cloudflare"))?
            .to_string();
        let mut zone = None;
        match kind {
            "lb_monitor" => {
                if present && str_field(r, "type").is_none() {
                    return Err("needs type (https, http, tcp…)".into());
                }
            }
            "lb_pool" => {
                if present {
                    let origins = r.get("origins").and_then(Value::as_array);
                    if origins.is_none_or(|o| o.is_empty()) {
                        return Err("needs origins".into());
                    }
                    if let Some(monitor) = str_field(r, "monitor") {
                        body["monitor"] = reference(spec, "monitor", monitor, "lb_monitor")?;
                    }
                }
            }
            "notification_policy" => {
                if present {
                    body = policy_body(r, body, spec)?;
                }
            }
            _ => {
                let z = str_field(r, "zone").ok_or("needs zone, the zone's name")?;
                if !hostname_ok(z) || !(name == z || name.ends_with(&format!(".{z}"))) {
                    return Err("name must be in its zone, and zone a domain name".into());
                }
                zone = Some(z.to_string());
                if present {
                    let pools = r
                        .get("default_pools")
                        .and_then(Value::as_array)
                        .filter(|p| !p.is_empty())
                        .ok_or("needs default_pools, the ids of this state's pools")?;
                    let mut refs = Vec::new();
                    for p in pools {
                        let id = p.as_str().ok_or("default_pools names pools by id")?;
                        refs.push(reference(spec, "default_pools", id, "lb_pool")?);
                    }
                    body["default_pools"] = Value::Array(refs);
                    let fallback = str_field(r, "fallback_pool")
                        .ok_or("needs fallback_pool, the id of one of this state's pools")?;
                    body["fallback_pool"] = reference(spec, "fallback_pool", fallback, "lb_pool")?;
                    if let Some(weights) = r
                        .pointer("/random_steering/pool_weights")
                        .and_then(Value::as_object)
                    {
                        let mut pairs = Vec::new();
                        for (id, weight) in weights {
                            let pool =
                                reference(spec, "random_steering.pool_weights", id, "lb_pool")?;
                            pairs.push(json!([pool, weight]));
                        }
                        body["random_steering"]["pool_weights"] = json!({ "$pairs": pairs });
                    }
                }
            }
        }
        Ok(Self {
            scope,
            account,
            zone,
            collection,
            name_field,
            name,
            body,
            present,
        })
    }

    /// The code `cloudflare.execute` runs for this object, answering
    /// `{status, diff}`. Everything declared is one JSON literal.
    pub fn code(&self, check: bool) -> String {
        let policy = self.collection == POLICIES;
        let want = json!({
            "scope": self.scope,
            "account": self.account,
            "zone": self.zone,
            "collection": self.collection,
            "name_field": self.name_field,
            "name": self.name,
            "body": self.body,
            "present": self.present,
            // The order of a policy's lists means nothing; a load balancer's
            // pools are tried in theirs.
            "unordered": policy,
            // Another object with this field's value does the same again.
            "alike": policy.then_some("alert_type"),
            "right": policy.then_some("Notifications Write"),
            "check": check,
        });
        format!(
            r#"async () => {{
  const want = {want};
  let readError = "";
  const ask = async (request) => {{
    try {{
      return await cloudflare.request(request);
    }} catch (e) {{
      return {{ success: false, errors: [String((e && e.message) || e)] }};
    }}
  }};
  const failure = (what, res, right) =>
    (what + " failed: " + JSON.stringify(res && Array.isArray(res.errors) && res.errors.length ? res.errors : res)).slice(0, 600)
    + (right ? "; if the token was refused, it needs the right " + right : "");
  const listed = (what, res, right) => {{
    if (res && res.success !== false && Array.isArray(res.result)) return res.result;
    readError = failure("reading " + what, res, right);
    return null;
  }};
  const write = async (request, done, more) => {{
    const res = await ask(request);
    if (res && res.success === false) return {{ status: "failed", diff: failure(request.method + " of " + want.name, res, want.right) }};
    return {{ status: "changed", diff: done, ...more }};
  }};
  let base;
  if (want.scope === "zone") {{
    const zones = listed("the zone " + want.zone, await ask({{ method: "GET", path: "/zones?name=" + encodeURIComponent(want.zone) }}));
    if (!zones) return {{ status: "failed", diff: readError }};
    const zone = zones[0];
    if (!zone) return {{ status: "failed", diff: "no zone " + want.zone }};
    base = "/zones/" + zone.id + "/" + want.collection;
  }} else {{
    base = "/accounts/" + want.account + "/" + want.collection;
  }}
  const named = async (path, field, name) => {{
    const all = listed(path, await ask({{ method: "GET", path }}));
    return all && all.filter((o) => o[field] === name);
  }};
  const held = listed(base, await ask({{ method: "GET", path: base }}), want.right);
  if (!held) return {{ status: "failed", diff: readError }};
  const found = held.filter((o) => o[want.name_field] === want.name);
  if (found.length > 1) return {{ status: "failed", diff: found.length + " objects named " + want.name + "; declare one" }};
  const have = found[0];
  if (!want.present) {{
    if (!have) return {{ status: "ok", diff: "absent" }};
    if (want.check) return {{ status: "changed", diff: "would delete " + want.name, object: "removed" }};
    return write({{ method: "DELETE", path: base + "/" + have.id }}, "deleted " + want.name, {{ object: "removed" }});
  }}
  const missing = [];
  const resolve = async (v) => {{
    if (Array.isArray(v)) return Promise.all(v.map(resolve));
    if (v && typeof v === "object") {{
      if (v.$ref) {{
        const r = v.$ref;
        const hits = await named("/accounts/" + want.account + "/" + r.collection, r.name_field, r.name);
        if (hits && hits.length === 1) return hits[0].id;
        missing.push(r.name);
        return "<" + r.name + ">";
      }}
      if (v.$pairs) {{
        const out = {{}};
        for (const [ref, w] of v.$pairs) out[await resolve(ref)] = w;
        return out;
      }}
      const out = {{}};
      for (const [k, x] of Object.entries(v)) out[k] = await resolve(x);
      return out;
    }}
    return v;
  }};
  const body = await resolve(want.body);
  if (readError) return {{ status: "failed", diff: readError }};
  if (missing.length && !want.check) return {{ status: "failed", diff: "no " + missing.join(", ") + " yet: apply the objects it refers to first" }};
  const project = (h, w) => {{
    if (Array.isArray(w)) return (Array.isArray(h) ? h : []).map((x, i) => project(x, w[i] === undefined ? w[0] : w[i]));
    if (w && typeof w === "object") {{
      const out = {{}};
      for (const k of Object.keys(w)) out[k] = project(h ? h[k] : undefined, w[k]);
      return out;
    }}
    return h === undefined ? null : h;
  }};
  if (!have) {{
    const alike = want.alike ? held.filter((o) => o[want.alike] === body[want.alike]).map((o) => o.name) : [];
    const beside = alike.length ? "; already there with the same " + want.alike + ": " + alike.join(", ") : "";
    if (want.check) return {{ status: "changed", diff: "would create " + want.name + beside, object: "added" }};
    return write({{ method: "POST", path: base, body }}, "created " + want.name + beside, {{ object: "added" }});
  }}
  const text = (v) => JSON.stringify(v, (_, x) => want.unordered && Array.isArray(x)
    ? [...x].sort((a, b) => (JSON.stringify(a) < JSON.stringify(b) ? -1 : 1))
    : x);
  const diffs = Object.keys(body).filter((k) => text(project(have[k], body[k])) !== text(body[k]));
  const equal = Object.keys(body).filter((k) => !diffs.includes(k));
  if (diffs.length === 0) return {{ status: "ok", diff: "in place", equal }};
  const differs = diffs.map((k) => ({{ name: k }}));
  if (want.check) return {{ status: "changed", diff: "would set " + diffs.join(", "), differs, equal }};
  return write({{ method: "PUT", path: base + "/" + have.id, body }}, "set " + diffs.join(", "), {{ differs, equal }});
}}"#
        )
    }
}

/// The settings of a zone a `zone_setting` may declare, each with the values
/// it takes (Cloudflare's API, "Edit zone setting"). A setting that is not
/// here is refused, so a state reaches no other path of the zone.
const ZONE_SETTINGS: &[(&str, &[&str])] = &[
    ("always_use_https", &["on", "off"]),
    ("min_tls_version", &["1.0", "1.1", "1.2", "1.3"]),
    // The encryption mode; `strict` is Full (strict).
    ("ssl", &["off", "flexible", "full", "strict"]),
    // Authenticated Origin Pulls for the whole zone.
    ("tls_client_auth", &["on", "off"]),
];

/// Where Cloudflare may be asked to place a D1 database or an R2 bucket.
const LOCATION_HINTS: &[&str] = &["wnam", "enam", "weur", "eeur", "apac", "oc"];

/// A Workers or Pages object, a zone's setting, a D1 database, an R2 bucket,
/// a Spectrum application whose origin is a Worker, the limit of a container
/// application or a Workers KV namespace, as a state declares it
/// (`worker_route`, `worker_domain`, `worker_settings`, `pages_project`,
/// `pages_domain`, `zone_setting`, `d1_database`, `r2_bucket`,
/// `spectrum_application`, `container_application`, `kv_namespace`): read from
/// its collection
/// (every page of it) by
/// the fields that name it, or, for a Worker's settings and a zone's setting,
/// read as one object. Only the declared fields
/// are compared; a change sends the declared body with the kind's own
/// request. A request a kind does not have (creating a Worker's settings,
/// updating a Pages domain) fails that object rather than being guessed.
#[derive(Debug, Clone, PartialEq)]
pub struct CfObject {
    /// `account` or `zone`.
    scope: &'static str,
    account: Option<String>,
    zone: Option<String>,
    /// The collection (or the one object) under the scope's base path.
    list: String,
    /// Read as one object rather than found in a collection.
    single: bool,
    /// The fields that name the object in its collection; of an object
    /// field, the declared part is matched.
    key: Value,
    /// Query parameters the list is read with, where Cloudflare's API
    /// filters by the key (a custom domain by its hostname); the key is
    /// still matched on what it answers.
    filter: Value,
    /// The field whose value a write's `{id}` is.
    id_field: &'static str,
    /// The declared object. A value `{"$worker": name}` is written as that
    /// Worker's tag, Cloudflare's immutable id of it, read when the code
    /// runs.
    body: Value,
    /// Fields sent only when the object is created and never compared,
    /// because Cloudflare does not answer them back.
    create_only: Value,
    create: Option<(&'static str, &'static str)>,
    update: Option<(&'static str, &'static str)>,
    delete: Option<&'static str>,
    present: bool,
}

/// A Worker's name: lowercase letters, digits, '-' or '_'.
fn script_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// A D1 database's name or a KV namespace's title: letters, digits, '-' or '_'.
pub(crate) fn database_ok(s: &str) -> bool {
    s.len() <= 63
        && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// An R2 bucket's name: 3 to 63 lowercase letters, digits and '-', with a
/// letter or digit at both ends.
pub(crate) fn bucket_ok(s: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    (3..=63).contains(&s.len())
        && edge(s.chars().next())
        && edge(s.chars().last())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A Pages project's name: lowercase letters, digits and '-'.
fn project_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 58
        && s.chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn in_zone(host: &str, zone: &str) -> bool {
    hostname_ok(host) && (host == zone || host.ends_with(&format!(".{zone}")))
}

impl CfObject {
    pub fn from_resource(r: &Value, spec: &ProviderStateSpec) -> Result<Self, String> {
        let kind = str_field(r, "kind").unwrap_or("");
        let present = str_field(r, "state") != Some("absent");
        let declared = |drop: &[&str]| {
            let mut body = r.as_object().cloned().unwrap_or_default();
            for k in ["id", "kind", "state"].iter().chain(drop) {
                body.remove(*k);
            }
            Value::Object(body)
        };
        let account = || {
            spec.account_id.clone().ok_or_else(|| {
                "needs spec.account_id: the object belongs to an account".to_string()
            })
        };
        let zone_of = || -> Result<String, String> {
            let z = str_field(r, "zone").ok_or("needs zone, the zone's name")?;
            if !hostname_ok(z) {
                return Err("zone must be a domain name".into());
            }
            Ok(z.to_string())
        };
        let script_of = || -> Result<String, String> {
            let s = str_field(r, "script").ok_or("needs script, the Worker's name")?;
            if !script_ok(s) {
                return Err(
                    "script must be a Worker's name: lowercase letters, digits, '-' or '_'".into(),
                );
            }
            Ok(s.to_string())
        };
        match kind {
            "worker_route" => {
                let zone = zone_of()?;
                let pattern =
                    str_field(r, "pattern").ok_or("needs pattern, as ask.example.com/*")?;
                let host = pattern.split('/').next().unwrap_or("");
                let host = host.trim_start_matches("*.").trim_start_matches('*');
                if pattern
                    .chars()
                    .any(|c| c.is_whitespace() || c == '"' || c == '\'')
                    || !in_zone(host, &zone)
                {
                    return Err("pattern must be in its zone, with no space or quote".into());
                }
                if present {
                    script_of()?;
                }
                Ok(Self {
                    scope: "zone",
                    account: None,
                    zone: Some(zone),
                    list: "workers/routes".into(),
                    single: false,
                    key: json!({ "pattern": pattern }),
                    filter: Value::Null,
                    id_field: "id",
                    body: declared(&["zone"]),
                    create_only: json!({}),
                    create: Some(("POST", "")),
                    update: Some(("PUT", "/{id}")),
                    delete: Some("/{id}"),
                    present,
                })
            }
            "worker_domain" => {
                let zone = zone_of()?;
                let hostname = str_field(r, "hostname").ok_or("needs hostname")?;
                if !in_zone(hostname, &zone) {
                    return Err("hostname must be in its zone".into());
                }
                let mut body = declared(&["zone"]);
                if present {
                    let service =
                        str_field(r, "service").ok_or("needs service, the Worker's name")?;
                    if !script_ok(service) {
                        return Err("service must be a Worker's name".into());
                    }
                    if body.get("environment").is_none() {
                        body["environment"] = json!("production");
                    }
                    body["zone_name"] = json!(zone);
                }
                Ok(Self {
                    scope: "account",
                    account: Some(account()?),
                    zone: None,
                    list: "workers/domains".into(),
                    single: false,
                    key: json!({ "hostname": hostname }),
                    filter: json!({ "hostname": hostname }),
                    id_field: "id",
                    body,
                    create_only: json!({}),
                    create: Some(("PUT", "")),
                    update: Some(("PUT", "")),
                    delete: Some("/{id}"),
                    present,
                })
            }
            "worker_settings" => {
                let script = script_of()?;
                if !present {
                    return Err("a Worker's settings cannot be absent: the Worker is deployed by its own repository, not declared here".into());
                }
                Ok(Self {
                    scope: "account",
                    account: Some(account()?),
                    zone: None,
                    list: format!("workers/scripts/{script}/script-settings"),
                    single: true,
                    key: Value::Null,
                    filter: Value::Null,
                    id_field: "id",
                    body: declared(&["script"]),
                    create_only: json!({}),
                    create: None,
                    update: Some(("PATCH", "")),
                    delete: None,
                    present,
                })
            }
            "pages_project" => {
                let name = str_field(r, "name").ok_or("needs name, the Pages project's name")?;
                if !project_ok(name) {
                    return Err(
                        "name must be a Pages project's name: lowercase letters, digits and '-'"
                            .into(),
                    );
                }
                if present && str_field(r, "production_branch").is_none() {
                    return Err("needs production_branch".into());
                }
                Ok(Self {
                    scope: "account",
                    account: Some(account()?),
                    zone: None,
                    list: "pages/projects".into(),
                    single: false,
                    key: json!({ "name": name }),
                    filter: Value::Null,
                    id_field: "name",
                    body: declared(&[]),
                    create_only: json!({}),
                    create: Some(("POST", "")),
                    update: Some(("PATCH", "/{id}")),
                    delete: Some("/{id}"),
                    present,
                })
            }
            "pages_domain" => {
                let project =
                    str_field(r, "project").ok_or("needs project, the Pages project's name")?;
                if !project_ok(project) {
                    return Err("project must be a Pages project's name".into());
                }
                let name = str_field(r, "name").ok_or("needs name, the custom domain")?;
                if !hostname_ok(name) {
                    return Err("name must be a domain name".into());
                }
                Ok(Self {
                    scope: "account",
                    account: Some(account()?),
                    zone: None,
                    list: format!("pages/projects/{project}/domains"),
                    single: false,
                    key: json!({ "name": name }),
                    filter: Value::Null,
                    id_field: "name",
                    body: declared(&["project"]),
                    create_only: json!({}),
                    create: Some(("POST", "")),
                    update: None,
                    delete: Some("/{id}"),
                    present,
                })
            }
            "zone_setting" => {
                let zone = zone_of()?;
                let setting = str_field(r, "setting").ok_or("needs setting, as tls_client_auth")?;
                let Some((_, values)) = ZONE_SETTINGS.iter().find(|(s, _)| *s == setting) else {
                    let known: Vec<&str> = ZONE_SETTINGS.iter().map(|(s, _)| *s).collect();
                    return Err(format!("setting must be one of {}", known.join(", ")));
                };
                if !present {
                    return Err(
                        "a zone's setting cannot be absent: declare the value it is to have".into(),
                    );
                }
                let value = str_field(r, "value")
                    .filter(|v| values.contains(v))
                    .ok_or_else(|| {
                        format!(
                            "value of {setting} must be one of {}, as text",
                            values.join(", ")
                        )
                    })?;
                Ok(Self {
                    scope: "zone",
                    account: None,
                    zone: Some(zone),
                    list: format!("settings/{setting}"),
                    single: true,
                    key: Value::Null,
                    filter: Value::Null,
                    id_field: "id",
                    body: json!({ "value": value }),
                    create_only: json!({}),
                    create: None,
                    update: Some(("PATCH", "")),
                    delete: None,
                    present,
                })
            }
            "d1_database" | "r2_bucket" => {
                let database = kind == "d1_database";
                let (what, hint) = if database {
                    ("a D1 database's name", "primary_location_hint")
                } else {
                    ("an R2 bucket's name", "locationHint")
                };
                let name = str_field(r, "name").ok_or_else(|| format!("needs name, {what}"))?;
                let named = if database {
                    database_ok(name)
                } else {
                    bucket_ok(name)
                };
                if !named {
                    return Err(format!("name must be {what}"));
                }
                if !present {
                    return Err("cannot be absent: it holds data, which no state deletes".into());
                }
                let given = declared(&["name", hint]);
                if given.as_object().is_some_and(|o| !o.is_empty()) {
                    return Err(format!("takes only name and {hint}"));
                }
                let mut create_only = json!({});
                if let Some(place) = r.get(hint) {
                    if !place.as_str().is_some_and(|p| LOCATION_HINTS.contains(&p)) {
                        return Err(format!(
                            "{hint} must be one of {}",
                            LOCATION_HINTS.join(", ")
                        ));
                    }
                    create_only[hint] = place.clone();
                }
                Ok(Self {
                    scope: "account",
                    account: Some(account()?),
                    zone: None,
                    list: if database { "d1/database" } else { "r2/buckets" }.into(),
                    single: false,
                    key: json!({ "name": name }),
                    filter: if database {
                        json!({ "name": name })
                    } else {
                        json!({ "name_contains": name, "per_page": "1000" })
                    },
                    id_field: if database { "uuid" } else { "name" },
                    body: json!({ "name": name }),
                    create_only,
                    create: Some(("POST", "")),
                    update: None,
                    delete: None,
                    present,
                })
            }
            "spectrum_application" => {
                let zone = zone_of()?;
                let name = str_field(r, "name").ok_or("needs name, the application's hostname")?;
                if !in_zone(name, &zone) {
                    return Err("name must be in its zone".into());
                }
                let protocol = str_field(r, "protocol").ok_or("needs protocol, as tcp/22")?;
                let port = protocol
                    .strip_prefix("tcp/")
                    .or_else(|| protocol.strip_prefix("udp/"))
                    .and_then(|p| p.parse::<u16>().ok().filter(|n| n.to_string() == p));
                if matches!(port, None | Some(0)) {
                    return Err("protocol must be one TCP or UDP port, as tcp/22".into());
                }
                let dns = json!({ "type": "CNAME", "name": name });
                let mut body = declared(&["zone", "name", "script"]);
                body["dns"] = dns.clone();
                if present {
                    body["traffic_type"] = json!("worker");
                    body["origin_worker_id"] = json!({ "$worker": script_of()? });
                }
                Ok(Self {
                    scope: "zone",
                    account: Some(account()?),
                    zone: Some(zone),
                    list: "spectrum/apps".into(),
                    single: false,
                    key: json!({ "dns": dns, "protocol": protocol }),
                    filter: Value::Null,
                    id_field: "id",
                    body,
                    create_only: json!({}),
                    create: Some(("POST", "")),
                    update: Some(("PUT", "/{id}")),
                    delete: Some("/{id}"),
                    present,
                })
            }
            // The deploy that made the application owns its image and starts
            // its rollouts, each with a request of its own; the limit is
            // changed without one.
            "container_application" => {
                let name =
                    str_field(r, "name").ok_or("needs name, the container application's name")?;
                if !database_ok(name) {
                    return Err(
                        "name must be a container application's name: letters, digits, '-' or '_'"
                            .into(),
                    );
                }
                if !present {
                    return Err("cannot be absent: the application is made and removed by its own deploy, not declared here".into());
                }
                let body = declared(&["name"]);
                let other = body
                    .as_object()
                    .is_some_and(|o| o.keys().any(|k| k != "max_instances"));
                if other {
                    return Err("takes only name and max_instances".into());
                }
                if body["max_instances"].as_u64().is_none_or(|n| n < 1) {
                    return Err(
                        "needs max_instances, a whole number of instances of at least 1".into(),
                    );
                }
                Ok(Self {
                    scope: "account",
                    account: Some(account()?),
                    zone: None,
                    list: "containers/applications".into(),
                    single: false,
                    key: json!({ "name": name }),
                    filter: Value::Null,
                    id_field: "id",
                    body,
                    create_only: json!({}),
                    create: None,
                    update: Some(("PATCH", "/{id}")),
                    delete: None,
                    present,
                })
            }
            "kv_namespace" => {
                let title = str_field(r, "title").ok_or("needs title, the KV namespace's title")?;
                if !database_ok(title) {
                    return Err(
                        "title must be a KV namespace's title: letters, digits, '-' or '_'".into(),
                    );
                }
                if !present {
                    return Err("cannot be absent: it holds data, which no state deletes".into());
                }
                let body = declared(&[]);
                if body.as_object().is_some_and(|o| o.len() > 1) {
                    return Err("takes only title".into());
                }
                Ok(Self {
                    scope: "account",
                    account: Some(account()?),
                    zone: None,
                    list: "storage/kv/namespaces".into(),
                    single: false,
                    key: json!({ "title": title }),
                    filter: json!({ "per_page": "100" }),
                    id_field: "id",
                    body,
                    create_only: json!({}),
                    create: Some(("POST", "")),
                    update: None,
                    delete: None,
                    present,
                })
            }
            _ => Err(
                "kind must be a Workers or Pages object, a zone's setting, a D1 database, an R2 bucket, a Spectrum application, a container application or a KV namespace"
                    .into(),
            ),
        }
    }

    /// The code `cloudflare.execute` runs for this object, answering
    /// `{status, diff}`. Everything declared is one JSON literal.
    pub fn code(&self, check: bool) -> String {
        let request = |r: Option<(&str, &str)>| {
            r.map(|(method, path)| json!({ "method": method, "path": path }))
                .unwrap_or(Value::Null)
        };
        // The one field whose values are safe to show, by the name it is told
        // under: a zone's setting, and a container application's limit.
        let shown = match self.list.strip_prefix("settings/") {
            Some(setting) => json!({ "name": setting, "field": "value" }),
            None if self.list == "containers/applications" => {
                json!({ "name": "max_instances", "field": "max_instances" })
            }
            None => Value::Null,
        };
        let want = json!({
            "scope": self.scope,
            "account": self.account,
            "zone": self.zone,
            "list": self.list,
            "single": self.single,
            "shown": shown,
            "key": self.key,
            "filter": self.filter,
            "id_field": self.id_field,
            "body": self.body,
            "create_only": self.create_only,
            // R2 answers its list of buckets under this field of the result.
            "items": (self.list == "r2/buckets").then_some("buckets"),
            // A Worker's configuration names its database, and its KV
            // namespace, by this id.
            "show_id": self.id_field == "uuid" || self.list == "storage/kv/namespaces",
            "create": request(self.create),
            "update": request(self.update),
            "delete": self.delete,
            "present": self.present,
            "check": check,
        });
        format!(
            r#"async () => {{
  const want = {want};
  let readError = "";
  const listed = (what, res) => {{
    if (res && res.success !== false && Array.isArray(res.result)) return res.result;
    readError = ("reading " + what + " failed: " + JSON.stringify(res && Array.isArray(res.errors) && res.errors.length ? res.errors : res)).slice(0, 600);
    return null;
  }};
  let base;
  if (want.scope === "zone") {{
    const zones = listed("the zone " + want.zone, await cloudflare.request({{ method: "GET", path: "/zones?name=" + encodeURIComponent(want.zone) }}));
    if (!zones) return {{ status: "failed", diff: readError }};
    const zone = zones[0];
    if (!zone) return {{ status: "failed", diff: "no zone " + want.zone }};
    base = "/zones/" + zone.id + "/" + want.list;
  }} else {{
    base = "/accounts/" + want.account + "/" + want.list;
  }}
  const project = (h, w) => {{
    if (Array.isArray(w)) return (Array.isArray(h) ? h : []).map((x, i) => project(x, w[i] === undefined ? w[0] : w[i]));
    if (w && typeof w === "object") {{
      const out = {{}};
      for (const k of Object.keys(w)) out[k] = project(h ? h[k] : undefined, w[k]);
      return out;
    }}
    return h === undefined ? null : h;
  }};
  const same = (h, w) => JSON.stringify(project(h, w)) === JSON.stringify(w);
  const label = want.key ? Object.values(want.key).map((v) => (v && typeof v === "object" ? v.name : v)).join(" ") : want.list;
  const listAll = async (path) => {{
    const out = [];
    const seen = new Set();
    for (let page = 1; page <= 100; page++) {{
      const answer = await cloudflare.request({{ method: "GET", path: page === 1 ? path : path + (path.includes("?") ? "&" : "?") + "page=" + page }});
      const items = listed(want.list, want.items && answer && answer.result ? {{ ...answer, result: answer.result[want.items] }} : answer);
      if (!items) return null;
      const fresh = items.filter((o) => !seen.has(JSON.stringify(o)));
      if (fresh.length === 0) break;
      for (const o of fresh) seen.add(JSON.stringify(o));
      out.push(...fresh);
      const info = answer.result_info || {{}};
      if (info.total_pages) {{
        if (page >= info.total_pages) break;
      }} else if (info.total_count) {{
        if (out.length >= info.total_count) break;
      }} else if (!(info.per_page && items.length >= info.per_page)) break;
    }}
    return out;
  }};
  let have;
  if (want.single) {{
    const one = await cloudflare.request({{ method: "GET", path: base }});
    if (!one || one.success === false) return {{ status: "failed", diff: ("reading " + want.list + " failed: " + JSON.stringify(one && one.errors ? one.errors : one)).slice(0, 600) }};
    have = one.result;
    if (!have) return {{ status: "failed", diff: "nothing at " + want.list + "; deploy it first" }};
  }} else {{
    const filter = new URLSearchParams(want.filter || {{}}).toString();
    const listedAll = await listAll(filter ? base + "?" + filter : base);
    if (!listedAll) return {{ status: "failed", diff: readError }};
    const found = listedAll.filter((o) => Object.entries(want.key).every(([k, v]) => same(o[k], v)));
    if (found.length > 1) return {{ status: "failed", diff: found.length + " objects match " + label + "; declare one" }};
    have = found[0];
  }}
  const at = (path) => base + path.replace("{{id}}", have ? encodeURIComponent(have[want.id_field]) : "");
  if (!want.present) {{
    if (!have) return {{ status: "ok", diff: "absent" }};
    if (!want.delete) return {{ status: "failed", diff: label + " cannot be deleted here" }};
    if (want.check) return {{ status: "changed", diff: "would delete " + label, object: "removed" }};
    const gone = await cloudflare.request({{ method: "DELETE", path: at(want.delete) }});
    if (gone && gone.success === false) return {{ status: "failed", diff: ("deleting " + label + " failed: " + JSON.stringify(gone.errors)).slice(0, 600) }};
    return {{ status: "changed", diff: "deleted " + label, object: "removed" }};
  }}
  const idOf = (o) => (want.show_id && o && o[want.id_field] ? ", id " + o[want.id_field] : "");
  for (const [k, v] of Object.entries(want.body)) {{
    if (!v || !v.$worker) continue;
    const scripts = listed("the Workers", await cloudflare.request({{ method: "GET", path: "/accounts/" + want.account + "/workers/scripts" }}));
    if (!scripts) return {{ status: "failed", diff: readError }};
    const script = scripts.find((s) => s.id === v.$worker);
    if (!script || !script.tag) return {{ status: "failed", diff: "no Worker " + v.$worker + " yet: deploy it first" }};
    want.body[k] = script.tag;
  }}
  if (!have) {{
    if (!want.create) return {{ status: "failed", diff: label + " does not exist and cannot be created here" }};
    if (want.check) return {{ status: "changed", diff: "would create " + label, object: "added" }};
    const made = await cloudflare.request({{ method: want.create.method, path: at(want.create.path), body: {{ ...want.body, ...want.create_only }} }});
    if (made && made.success === false) return {{ status: "failed", diff: ("creating " + label + " failed: " + JSON.stringify(made.errors)).slice(0, 600) }};
    return {{ status: "changed", diff: "created " + label + idOf(made && made.result), object: "added" }};
  }}
  const diffs = Object.keys(want.body).filter((k) => !same(have[k], want.body[k]));
  const equal = Object.keys(want.body).filter((k) => !diffs.includes(k));
  if (diffs.length === 0) return {{ status: "ok", diff: "in place" + idOf(have), equal }};
  const values = want.shown && {{ name: want.shown.name, from: have[want.shown.field] ?? null, to: want.body[want.shown.field] }};
  const differs = values ? [values] : diffs.map((k) => ({{ name: k }}));
  if (!want.update) return {{ status: "failed", diff: diffs.join(", ") + " differs and cannot be updated here; delete and recreate it" }};
  const change = values ? values.name + " from " + JSON.stringify(values.from) + " to " + JSON.stringify(values.to) : diffs.join(", ");
  if (want.check) return {{ status: "changed", diff: "would set " + change, differs, equal }};
  const written = await cloudflare.request({{ method: want.update.method, path: at(want.update.path), body: want.body }});
  if (written && written.success === false) return {{ status: "failed", diff: ("setting " + change + " failed: " + JSON.stringify(written.errors)).slice(0, 600) }};
  return {{ status: "changed", diff: "set " + change, differs, equal }};
}}"#
        )
    }
}

/// A DNS record as a state declares it.
#[derive(Debug, Clone, PartialEq)]
pub struct DnsRecord {
    pub zone: String,
    pub record_type: String,
    pub name: String,
    pub content: Option<String>,
    pub proxied: Option<bool>,
    pub ttl: Option<u64>,
    pub present: bool,
}

fn hostname_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '*')
        })
}

impl DnsRecord {
    pub fn from_resource(r: &Value) -> Result<Self, String> {
        let zone = str_field(r, "zone").ok_or("needs zone, the zone's name")?;
        let name = str_field(r, "name").ok_or("needs name, the record's full name")?;
        let record_type = str_field(r, "type").ok_or("needs type")?;
        if !hostname_ok(zone) {
            return Err("zone must be a domain name".into());
        }
        if !hostname_ok(name) {
            return Err("name must be a domain name".into());
        }
        if name != zone && !name.ends_with(&format!(".{zone}")) {
            return Err("name must be in its zone".into());
        }
        if !DNS_TYPES.contains(&record_type) {
            return Err(format!("type must be one of {}", DNS_TYPES.join(", ")));
        }
        let present = str_field(r, "state") != Some("absent");
        let content = str_field(r, "content").map(str::to_string);
        if present && content.is_none() {
            return Err("needs content, or state: absent".into());
        }
        let proxied = r.get("proxied").and_then(Value::as_bool);
        let ttl = r.get("ttl").and_then(Value::as_u64);
        if let Some(ttl) = ttl {
            if ttl != 1 && !(60..=86_400).contains(&ttl) {
                return Err("ttl must be 1 (automatic) or 60-86400 seconds".into());
            }
        }
        Ok(Self {
            zone: zone.to_string(),
            record_type: record_type.to_string(),
            name: name.to_string(),
            content,
            proxied,
            ttl,
            present,
        })
    }

    /// The code `cloudflare.execute` runs for this record. It answers
    /// `{ status: "ok" | "changed" | "failed", diff }`, as a host resource
    /// does. The declared record is one JSON literal; the code never builds
    /// a request from anything else.
    pub fn code(&self, check: bool) -> String {
        let want = json!({
            "zone": self.zone,
            "type": self.record_type,
            "name": self.name,
            "content": self.content,
            "proxied": self.proxied,
            "ttl": self.ttl,
            "present": self.present,
            "check": check,
        });
        format!(
            r#"async () => {{
  const want = {want};
  let readError = "";
  const listed = (what, res) => {{
    if (res && res.success !== false && Array.isArray(res.result)) return res.result;
    readError = ("reading " + what + " failed: " + JSON.stringify(res && Array.isArray(res.errors) && res.errors.length ? res.errors : res)).slice(0, 600);
    return null;
  }};
  const zones = listed("the zone " + want.zone, await cloudflare.request({{ method: "GET", path: "/zones?name=" + encodeURIComponent(want.zone) }}));
  if (!zones) return {{ status: "failed", diff: readError }};
  const zone = zones[0];
  if (!zone) return {{ status: "failed", diff: "no zone " + want.zone }};
  const base = "/zones/" + zone.id + "/dns_records";
  const records = listed(want.name, await cloudflare.request({{ method: "GET", path: base + "?type=" + want.type + "&name=" + encodeURIComponent(want.name) }}));
  if (!records) return {{ status: "failed", diff: readError }};
  if (records.length > 1) return {{ status: "failed", diff: records.length + " " + want.type + " records named " + want.name + "; declare one" }};
  const have = records[0];
  if (!want.present) {{
    if (!have) return {{ status: "ok", diff: "absent" }};
    if (want.check) return {{ status: "changed", diff: "would delete " + have.content, object: "removed" }};
    await cloudflare.request({{ method: "DELETE", path: base + "/" + have.id }});
    return {{ status: "changed", diff: "deleted " + have.content, object: "removed" }};
  }}
  const body = {{ type: want.type, name: want.name, content: want.content }};
  if (want.proxied !== null) body.proxied = want.proxied;
  if (want.ttl !== null) body.ttl = want.ttl;
  if (!have) {{
    if (want.check) return {{ status: "changed", diff: "would create " + want.content, object: "added" }};
    await cloudflare.request({{ method: "POST", path: base, body }});
    return {{ status: "changed", diff: "created " + want.content, object: "added" }};
  }}
  const diffs = [];
  if (have.content !== want.content) diffs.push("content " + have.content + " -> " + want.content);
  if (want.proxied !== null && have.proxied !== want.proxied) diffs.push("proxied " + have.proxied + " -> " + want.proxied);
  if (want.ttl !== null && have.ttl !== want.ttl) diffs.push("ttl " + have.ttl + " -> " + want.ttl);
  const declared = ["content", "proxied", "ttl"].filter((k) => want[k] !== null);
  const equal = declared.filter((k) => have[k] === want[k]);
  if (diffs.length === 0) return {{ status: "ok", diff: "in place", equal }};
  const differs = declared.filter((k) => have[k] !== want[k]).map((k) => ({{ name: k, from: have[k], to: want[k] }}));
  if (want.check) return {{ status: "changed", diff: "would set " + diffs.join("; "), differs, equal }};
  await cloudflare.request({{ method: "PATCH", path: base + "/" + have.id, body }});
  return {{ status: "changed", diff: "set " + diffs.join("; "), differs, equal }};
}}"#
        )
    }
}

/// A provider state is active or archived, as a host state is (ADR-148).
pub type ProviderStateStatus = crate::domain::host_state::HostStateStatus;

/// One stored version of a tenant's provider state.
#[derive(Debug, Clone, Serialize)]
pub struct ProviderState {
    pub id: uuid::Uuid,
    pub tenant_id: crate::domain::shared_kernel::TenantId,
    pub name: String,
    pub version: i32,
    pub status: ProviderStateStatus,
    pub manifest_yaml: String,
    pub manifest: ProviderStateManifest,
    /// The registration it was stored with; `None` for one stored before
    /// states kept it whose registration was gone.
    pub registration: Option<RegistrationPin>,
    pub created_by: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[async_trait::async_trait]
pub trait ProviderStateRepository: Send + Sync {
    /// Store `manifest` as the next version of its name in `tenant`, the new
    /// version active and the previous one archived. It keeps `registration`,
    /// the one it was checked against.
    async fn save_version(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        manifest_yaml: &str,
        manifest: &ProviderStateManifest,
        registration: &RegistrationPin,
        created_by: &str,
    ) -> Result<ProviderState, crate::domain::repository::RepositoryError>;
    async fn get_active(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        name: &str,
    ) -> Result<Option<ProviderState>, crate::domain::repository::RepositoryError>;
    /// One version of a name, active or not.
    async fn get_version(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        name: &str,
        version: i32,
    ) -> Result<Option<ProviderState>, crate::domain::repository::RepositoryError>;
    /// Every stored version of a name, the newest first, as it was
    /// registered; none for a name that never was.
    async fn list_versions(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        name: &str,
    ) -> Result<
        Vec<crate::domain::state_versions::StateVersion>,
        crate::domain::repository::RepositoryError,
    >;
    async fn list_active(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
    ) -> Result<Vec<ProviderState>, crate::domain::repository::RepositoryError>;
    async fn archive(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        name: &str,
    ) -> Result<bool, crate::domain::repository::RepositoryError>;
    /// Record that `person` had an apply of `version` of `name` approved
    /// through the calls `calls_sha256` digests, before the first of them is
    /// made.
    async fn record_apply(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        person: &str,
        name: &str,
        version: i32,
        calls_sha256: &str,
    ) -> Result<(), crate::domain::repository::RepositoryError>;
    /// Whether such an apply was recorded for `person`.
    async fn was_applied(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        person: &str,
        name: &str,
        version: i32,
        calls_sha256: &str,
    ) -> Result<bool, crate::domain::repository::RepositoryError>;
}

/// An apply as it is recorded: tenant, person, state, version and calls'
/// digest.
type AppliedVersion = (
    crate::domain::shared_kernel::TenantId,
    String,
    String,
    i32,
    String,
);

/// The store without a database.
#[derive(Default)]
pub struct InMemoryProviderStateRepository {
    rows: parking_lot::Mutex<Vec<ProviderState>>,
    applies: parking_lot::Mutex<std::collections::HashSet<AppliedVersion>>,
}

#[async_trait::async_trait]
impl ProviderStateRepository for InMemoryProviderStateRepository {
    async fn save_version(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        manifest_yaml: &str,
        manifest: &ProviderStateManifest,
        registration: &RegistrationPin,
        created_by: &str,
    ) -> Result<ProviderState, crate::domain::repository::RepositoryError> {
        let mut rows = self.rows.lock();
        let name = &manifest.metadata.name;
        let mut version = 0;
        for r in rows
            .iter_mut()
            .filter(|r| &r.tenant_id == tenant && &r.name == name)
        {
            r.status = ProviderStateStatus::Archived;
            version = version.max(r.version);
        }
        let state = ProviderState {
            id: uuid::Uuid::new_v4(),
            tenant_id: tenant.clone(),
            name: name.clone(),
            version: version + 1,
            status: ProviderStateStatus::Active,
            manifest_yaml: manifest_yaml.to_string(),
            manifest: manifest.clone(),
            registration: Some(registration.clone()),
            created_by: created_by.to_string(),
            created_at: chrono::Utc::now(),
        };
        rows.push(state.clone());
        Ok(state)
    }

    async fn get_active(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        name: &str,
    ) -> Result<Option<ProviderState>, crate::domain::repository::RepositoryError> {
        Ok(self
            .rows
            .lock()
            .iter()
            .find(|r| {
                &r.tenant_id == tenant && r.name == name && r.status == ProviderStateStatus::Active
            })
            .cloned())
    }

    async fn get_version(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        name: &str,
        version: i32,
    ) -> Result<Option<ProviderState>, crate::domain::repository::RepositoryError> {
        Ok(self
            .rows
            .lock()
            .iter()
            .find(|r| &r.tenant_id == tenant && r.name == name && r.version == version)
            .cloned())
    }

    async fn list_versions(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        name: &str,
    ) -> Result<
        Vec<crate::domain::state_versions::StateVersion>,
        crate::domain::repository::RepositoryError,
    > {
        let rows = self.rows.lock();
        let mut versions: Vec<crate::domain::state_versions::StateVersion> = rows
            .iter()
            .filter(|r| &r.tenant_id == tenant && r.name == name)
            .map(Into::into)
            .collect();
        versions.sort_by_key(|v| std::cmp::Reverse(v.version));
        Ok(versions)
    }

    async fn list_active(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
    ) -> Result<Vec<ProviderState>, crate::domain::repository::RepositoryError> {
        let mut list: Vec<_> = self
            .rows
            .lock()
            .iter()
            .filter(|r| &r.tenant_id == tenant && r.status == ProviderStateStatus::Active)
            .cloned()
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(list)
    }

    async fn archive(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        name: &str,
    ) -> Result<bool, crate::domain::repository::RepositoryError> {
        let mut done = false;
        for r in self.rows.lock().iter_mut().filter(|r| {
            &r.tenant_id == tenant && r.name == name && r.status == ProviderStateStatus::Active
        }) {
            r.status = ProviderStateStatus::Archived;
            done = true;
        }
        Ok(done)
    }

    async fn record_apply(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        person: &str,
        name: &str,
        version: i32,
        calls_sha256: &str,
    ) -> Result<(), crate::domain::repository::RepositoryError> {
        let apply: AppliedVersion = (
            tenant.clone(),
            person.into(),
            name.into(),
            version,
            calls_sha256.into(),
        );
        self.applies.lock().insert(apply);
        Ok(())
    }

    async fn was_applied(
        &self,
        tenant: &crate::domain::shared_kernel::TenantId,
        person: &str,
        name: &str,
        version: i32,
        calls_sha256: &str,
    ) -> Result<bool, crate::domain::repository::RepositoryError> {
        let apply: AppliedVersion = (
            tenant.clone(),
            person.into(),
            name.into(),
            version,
            calls_sha256.into(),
        );
        Ok(self.applies.lock().contains(&apply))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The platform's Cloudflare registration, as migration 074 seeds it.
    fn cloudflare() -> ProviderRegistrationSpec {
        serde_json::from_value(json!({
            "name": "cloudflare",
            "server": "cloudflare",
            "kinds": crate::domain::provider_registration::CLOUDFLARE_KINDS
                .iter()
                .map(|k| json!({ "kind": k, "mode": "code", "tool": "execute", "generator": "cloudflare" }))
                .collect::<Vec<_>>(),
        }))
        .unwrap()
    }

    fn parse(yaml: &str) -> Result<ProviderStateManifest, Vec<String>> {
        ProviderStateManifest::parse(yaml, Some(&cloudflare()))
    }

    /// The code tool's arguments per resource, `(id, args)`.
    fn execute_calls(m: &ProviderStateManifest, check: bool) -> Vec<(String, Value)> {
        m.calls(&cloudflare(), check)
            .into_iter()
            .map(|(id, call)| match call {
                ProviderCall::Execute { tool, args } => {
                    assert_eq!(tool, "execute");
                    (id, args)
                }
                other => panic!("expected an execute call, got {other:?}"),
            })
            .collect()
    }

    const DNS: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata:
  name: zaru-dns
spec:
  provider: cloudflare
  resources:
    - { id: api, kind: dns_record, zone: myzaru.com, type: CNAME, name: api.myzaru.com, content: lb.myzaru.com, proxied: true }
    - { id: old, kind: dns_record, zone: myzaru.com, type: A, name: old.myzaru.com, state: absent }
"#;

    #[test]
    fn a_dns_state_parses_and_becomes_one_execute_per_record() {
        let m = parse(DNS).expect("valid");
        let calls = execute_calls(&m, true);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "api");
        let code = calls[0].1["code"].as_str().unwrap();
        assert!(code.starts_with("async () => {"));
        assert!(code.contains(r#""check":true"#), "{code}");
        assert!(code.contains(r#""content":"lb.myzaru.com""#), "{code}");
        assert!(calls[0].1.get("account_id").is_none());
        let apply = execute_calls(&m, false);
        assert!(apply[1].1["code"]
            .as_str()
            .unwrap()
            .contains(r#""present":false"#));
    }

    /// A declared value is a JSON literal in the code, never code: a quote
    /// or a backtick in it cannot end the literal.
    #[test]
    fn a_value_never_escapes_its_literal() {
        let r = json!({ "id": "t", "kind": "dns_record", "zone": "example.com", "type": "TXT",
            "name": "x.example.com", "content": "\"; await cloudflare.request({method:\"DELETE\"}); \"`${1}`" });
        let code = DnsRecord::from_resource(&r).unwrap().code(true);
        let literal = code.lines().nth(1).unwrap().trim();
        let parsed: Value = serde_json::from_str(
            literal
                .trim_start_matches("const want = ")
                .trim_end_matches(';'),
        )
        .expect("the declared record is one JSON literal");
        assert_eq!(parsed["content"], r["content"]);
    }

    #[test]
    fn bad_records_are_refused_with_every_problem() {
        let bad = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: Bad }
spec:
  provider: cloudflare
  account_id: nope
  resources:
    - { id: a, kind: dns_record, zone: example.com, type: CNAME, name: api.other.com, content: x }
    - { id: a, kind: dns_record, zone: example.com, type: SPF, name: example.com, content: x }
    - { id: c, kind: dns_record, zone: example.com, type: A, name: example.com }
    - { id: d, kind: dns_record, zone: example.com, type: A, name: d.example.com, content: 192.0.2.4, ttl: 5 }
    - { id: e, kind: waf_rule }
"#;
        let p = parse(bad).unwrap_err();
        for needle in [
            "metadata.name",
            "account_id",
            "name must be in its zone",
            "duplicate id",
            "type must be one of",
            "needs content",
            "ttl must be",
            "kind must be one of",
        ] {
            assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
        }
    }

    const LB: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: edge-lb }
spec:
  provider: cloudflare
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
  resources:
    - { id: ready, kind: lb_monitor, description: "edge readiness", type: https, path: /health/ready, expected_codes: "200" }
    - id: vm
      kind: lb_pool
      name: aegis-vm
      monitor: ready
      origins: [ { name: vm-1.example.com, address: 192.0.2.10, enabled: true } ]
    - id: api
      kind: load_balancer
      zone: myzaru.com
      name: api.myzaru.com
      default_pools: [vm]
      fallback_pool: vm
      proxied: true
      random_steering: { default_weight: 1, pool_weights: { vm: 1 } }
"#;

    /// ADR-157 D11: the Load Balancing objects of edge-lb.sh, as resources
    /// that refer to each other by id; a reference becomes a lookup by name.
    #[test]
    fn load_balancing_objects_refer_to_each_other_by_name() {
        let m = parse(LB).expect("valid");
        let calls = execute_calls(&m, true);
        assert_eq!(calls.len(), 3);
        let pool = calls[1].1["code"].as_str().unwrap();
        assert!(pool.contains(r#""monitor":{"$ref":{"collection":"load_balancers/monitors","name":"edge readiness","name_field":"description"}}"#), "{pool}");
        let lb = calls[2].1["code"].as_str().unwrap();
        assert!(lb.contains(r#""fallback_pool":{"$ref""#), "{lb}");
        assert!(lb.contains(r#""$pairs""#), "{lb}");
        assert!(!lb.contains("accountId"));
    }

    #[test]
    fn a_reference_must_name_a_resource_of_the_right_kind() {
        let bad = LB
            .replace("monitor: ready", "monitor: vm")
            .replace("fallback_pool: vm", "fallback_pool: nope");
        let p = parse(&bad).unwrap_err();
        for needle in [
            "monitor must be the id of a lb_monitor",
            "fallback_pool must be the id of a lb_pool",
        ] {
            assert!(p.iter().any(|x| x.contains(needle)), "{needle}: {p:?}");
        }
        let no_account = LB.replace("  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9\n", "");
        assert!(parse(&no_account)
            .unwrap_err()
            .iter()
            .any(|x| x.contains("account_id")));
    }
}

#[cfg(test)]
#[path = "provider_state_cloudflare_tests.rs"]
mod cloudflare_tests;

#[cfg(test)]
#[path = "provider_state_cloudflare_read_tests.rs"]
mod cloudflare_read_tests;
