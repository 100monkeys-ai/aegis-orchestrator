// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Host state (ADR-157 D2): a tenant's declared state for a set of edge
//! hosts, a manifest kind beside `Agent` and `Workflow`.
//!
//! ```yaml
//! apiVersion: 100monkeys.ai/v1
//! kind: HostState
//! metadata:
//!   name: chrony
//!   description: Time sync on every member
//! spec:
//!   target: { Selector: { tags: [ { Has: member } ] } }
//!   resources:
//!     - { id: pkg, kind: package, name: chrony }
//!     - { id: svc, kind: service, name: chrony, enabled: true, running: true }
//! ```
//!
//! The resources are applied on each target edge by `host.apply`, which
//! reads the host first and acts only where it differs.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

use crate::domain::edge::EdgeTarget;
use crate::domain::manifest_reading::{self, unfit, Field, Holds, Shape};
use crate::domain::repository::RepositoryError;
use crate::domain::shared_kernel::TenantId;
use crate::domain::workspace_secrets::lines_sought;

pub mod fields;
mod tree_files;
pub use tree_files::{files_named, named_text, with_named_texts, CONTENT_FROM_MAX_BYTES};

/// The security context a host state is applied under on its edges, unless
/// the manifest names another.
pub const DEFAULT_HOST_CONTEXT: &str = "host-admin";

/// The resource kinds `host.apply` implements.
pub const RESOURCE_KINDS: &[&str] = &[
    "file",
    "directory",
    "package",
    "service",
    "user",
    "group",
    "sysctl",
    "firewall",
    "command",
    "pod",
    "certificate",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostStateManifest {
    #[serde(rename = "apiVersion")]
    pub api_version: String,
    pub kind: String,
    pub metadata: HostStateMetadata,
    pub spec: HostStateSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostStateMetadata {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HostStateSpec {
    /// The edges the state applies to: a node, a group, a selector, or all.
    pub target: EdgeTarget,
    /// The security context the edges apply it under (default `host-admin`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security_context: Option<String>,
    /// Keep applying after a failed resource.
    #[serde(default)]
    pub continue_on_failure: bool,
    /// The ordered resources; each a JSON object with an `id` and a `kind`.
    pub resources: Vec<Value>,
    /// Plain values a resource names as `((vars.NAME))`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, String>,
    /// Plain values of one host each, by its edge's node id, named as those
    /// of `vars` are (ADR-157 Update `values-per-server-2026-12-23`). Never a
    /// secret: they are shown on the approval card.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host_vars: BTreeMap<String, BTreeMap<String, String>>,
    /// Secrets a resource names as `((secret.NAME))`, each `path#field` in
    /// the tenant's `host-states/` store in OpenBao. The orchestrator reads
    /// them when it plans or applies, and the state holds only their names.
    /// The path may name a value, as `((vars.NAME))/core#role_id`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, String>,
}

/// Whether `value` is a target, as its own type reads it.
fn is_a_target(value: &Value) -> bool {
    EdgeTarget::deserialize(value).is_ok()
}

/// Whether `value` maps each host to a map of names to text.
fn are_values_of_hosts(value: &Value) -> bool {
    let texts = |own: &Value| {
        own.as_object()
            .is_some_and(|own| own.values().all(Value::is_string))
    };
    value
        .as_object()
        .is_some_and(|hosts| hosts.values().all(texts))
}

/// What a host state's manifest holds, for the refusal of one that does not.
const SHAPE: Shape = Shape {
    fields: &[
        Field::needed("apiVersion", Holds::Text),
        Field::needed("kind", Holds::Text),
        Field::needed("metadata", Holds::Fields(METADATA)),
        Field::needed("spec", Holds::Fields(SPEC)),
    ],
    closed: true,
};

const METADATA: &[Field] = &[
    Field::needed("name", Holds::Text),
    Field::optional("description", Holds::Text),
    Field::optional("labels", Holds::Texts),
];

const SPEC: &[Field] = &[
    Field::needed(
        "target",
        Holds::As(
            is_a_target,
            "All, or one of Node, Group and Selector with its value",
        ),
    ),
    Field::optional("security_context", Holds::Text),
    Field::optional("continue_on_failure", Holds::Flag),
    Field::needed("resources", Holds::List),
    Field::optional("vars", Holds::Texts),
    Field::optional(
        "host_vars",
        Holds::As(
            are_values_of_hosts,
            "a map of node ids, each to a map of names to text",
        ),
    ),
    Field::optional("secrets", Holds::Texts),
];

/// One secret a state names: its OpenBao path under `host-states/` and its
/// field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRef {
    pub path: String,
    pub field: String,
}

impl SecretRef {
    /// `path#field`, the path relative to the tenant's `host-states/`:
    /// segments of letters, digits, `-`, `_` and `.`, no `..`, no leading
    /// `/`.
    pub fn parse(reference: &str) -> Option<Self> {
        let (path, field) = reference.split_once('#')?;
        let segment_ok = |s: &str| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        let field_ok = !field.is_empty()
            && field
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
        (path.split('/').all(segment_ok) && field_ok).then(|| Self {
            path: path.to_string(),
            field: field.to_string(),
        })
    }
}

/// The kinds a host checks with its own programs or by reading a file, and
/// starts nothing the state names. A plan sends every other kind only once
/// an apply of its version was approved for the host, so a kind is added
/// here or its plan waits for that approval.
const CHECKED_BY_THE_HOST: &[&str] = &[
    "file",
    "directory",
    "package",
    "service",
    "user",
    "group",
    "sysctl",
    "firewall",
    "pod",
    "certificate",
];

/// What a plan answers for a resource it did not send.
pub const NOT_CHECKED: &str = "not checked: this version is not approved yet";

/// Whether checking the rendered resource `r` starts a program the state
/// names: a kind that is one, or a name the host's own programs would read
/// as an option (a fact is rendered on the host, so it may become one).
fn check_starts_a_program(r: &Value) -> bool {
    let kind = str_field(r, "kind").unwrap_or("");
    let mut names = ["name", "user", "owner", "group"]
        .iter()
        .filter_map(|k| str_field(r, k));
    !CHECKED_BY_THE_HOST.contains(&kind)
        || names.any(|v| v.starts_with('-') || v.starts_with("((facts."))
}

/// Whether a check of the rendered resource `r` would compare a secret that is
/// still named in it: its value was not read, because nobody approved the
/// state (AEGIS ADR-157). A field only an apply uses is not compared.
fn waits_for_a_secret(r: &Value) -> bool {
    let of_an_apply = used_by_an_apply_only(r);
    let mut waits = false;
    let fields = r.as_object().into_iter().flatten();
    for (_, value) in fields.filter(|(field, _)| !of_an_apply.contains(&field.as_str())) {
        each_string(value, &mut |s| {
            let named = placeholders(s);
            waits |= named.iter().any(|(_, scope, _)| *scope == "secret");
        });
    }
    waits
}

/// The rendered `state` as a plan sends it to a host its version is not
/// approved for: without the resources whose check starts a program it
/// names. Those come back with their places in the state's order, each as
/// the plan's answer reports it.
pub fn without_programs(state: &Value) -> (Value, Vec<(usize, Value)>) {
    let mut sent = Vec::new();
    let mut held = Vec::new();
    let resources = state.get("resources").and_then(Value::as_array);
    for (i, r) in resources.into_iter().flatten().enumerate() {
        if !check_starts_a_program(r) {
            sent.push(r.clone());
            continue;
        }
        let would = match r.get("run") {
            Some(Value::String(line)) => Some(line.clone()),
            Some(Value::Array(argv)) => {
                let words: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
                Some(words.join(" "))
            }
            _ => None,
        };
        let diff = match would {
            Some(run) => format!("{NOT_CHECKED}; an apply would run {run}"),
            None => NOT_CHECKED.to_string(),
        };
        held.push((
            i,
            serde_json::json!({
                "id": r["id"], "kind": r["kind"], "status": "not_checked", "diff": diff,
            }),
        ));
    }
    let mut state = state.clone();
    state["resources"] = Value::Array(sent);
    (state, held)
}

/// `((secret.NAME))` and `((vars.NAME))`, spaces allowed inside the parens.
fn placeholders(s: &str) -> Vec<(std::ops::Range<usize>, &str, &str)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(open) = s[from..].find("((").map(|i| i + from) {
        let Some(close) = s[open + 2..].find("))").map(|i| i + open + 2) else {
            break;
        };
        let inner = s[open + 2..close].trim();
        if let Some((scope, name)) = inner.split_once('.') {
            if matches!(scope, "secret" | "vars") && ident_ok(name) {
                out.push((open..close + 2, scope, name));
            }
        }
        from = close + 2;
    }
    out
}

/// `s` with each `((vars.NAME))` that `vars` holds replaced.
fn fill_vars(s: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for (range, scope, name) in placeholders(s) {
        if let Some(value) = vars.get(name).filter(|_| scope == "vars") {
            out.push_str(&s[last..range.start]);
            out.push_str(value);
            last = range.end;
        }
    }
    out.push_str(&s[last..]);
    out
}

fn ident_ok(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `<mount>/issue/<role>`: one PKI role's issue endpoint and nothing else
/// (zaru ITEM-1549 v3), each segment letters, digits, `-`, `_` and `.`.
pub fn pki_issue_path_ok(pki: &str) -> bool {
    let segment_ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let parts: Vec<&str> = pki.split('/').collect();
    parts.len() == 3 && parts[1] == "issue" && segment_ok(parts[0]) && segment_ok(parts[2])
}

/// `s` is exactly one `((secret.NAME))`, so a credential is never written
/// into a state as a literal.
fn one_secret_placeholder(s: &str) -> bool {
    let found = placeholders(s);
    found.len() == 1 && found[0].0 == (0..s.len()) && found[0].1 == "secret"
}

/// A file's `diff` with `differs` for the sizes of its content and, when given,
/// `created` for the size of a new one.
fn without_sizes(diff: &str, differs: &str, created: Option<&str>) -> String {
    let parts = diff.split("; ").map(|part| {
        if part.starts_with("content ") && part.ends_with(" bytes") {
            differs
        } else if part.starts_with("created (") {
            created.unwrap_or(part)
        } else {
            part
        }
    });
    parts.collect::<Vec<_>>().join("; ")
}

/// `v` holds a `((secret.NAME))`.
fn names_a_secret(v: &Value) -> bool {
    let mut found = false;
    each_string(v, &mut |s| {
        let named = placeholders(s);
        found |= named.iter().any(|(_, scope, _)| *scope == "secret");
    });
    found
}

fn each_string(v: &Value, f: &mut dyn FnMut(&str)) {
    match v {
        Value::String(s) => f(s),
        Value::Array(a) => a.iter().for_each(|x| each_string(x, f)),
        Value::Object(o) => o.values().for_each(|x| each_string(x, f)),
        _ => {}
    }
}

fn map_strings(v: &Value, f: &dyn Fn(&str) -> String) -> Value {
    match v {
        Value::String(s) => Value::String(f(s)),
        Value::Array(a) => Value::Array(a.iter().map(|x| map_strings(x, f)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), map_strings(x, f)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `manifest_yaml` with `vars` set in its `spec.vars`, or None when each
/// already has that value. The rest of the manifest is kept as written.
pub fn with_vars(
    manifest_yaml: &str,
    vars: &BTreeMap<String, String>,
) -> Result<Option<String>, String> {
    let mut doc = manifest_reading::yaml_value(manifest_yaml)?;
    let spec = doc
        .get_mut("spec")
        .and_then(Value::as_object_mut)
        .ok_or("the state has no spec")?;
    let current = spec
        .entry("vars")
        .or_insert_with(|| Value::Object(Default::default()))
        .as_object_mut()
        .ok_or("spec.vars is not a map")?;
    if vars
        .iter()
        .all(|(k, v)| current.get(k).and_then(Value::as_str) == Some(v.as_str()))
    {
        return Ok(None);
    }
    for (k, v) in vars {
        current.insert(k.clone(), Value::String(v.clone()));
    }
    serde_yaml::to_string(&doc)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// The manifest a deploy registers from the HostState file `path` of its
/// run's tree (AEGIS ADR-157 Update `host-state-from-the-cut-2026-12-22`,
/// H3): the file as written, with the step's `vars` set, refused unless it
/// is a valid HostState named `name`.
pub fn manifest_from_tree(
    name: &str,
    path: &str,
    bytes: &[u8],
    vars: &BTreeMap<String, String>,
) -> Result<String, String> {
    let written = std::str::from_utf8(bytes)
        .map_err(|_| format!("'{path}' of the run's tree is not UTF-8 text"))?;
    let manifest = match HostStateManifest::parse(written) {
        Ok(manifest) => manifest,
        Err(problems) => {
            return Err(format!(
                "'{path}' of the run's tree is not a valid host state: {}",
                problems.join("; ")
            ))
        }
    };
    if manifest.metadata.name != name {
        return Err(format!(
            "'{path}' of the run's tree is another host state: its metadata.name must be {name:?}"
        ));
    }
    match with_vars(written, vars) {
        Ok(Some(yaml)) => Ok(yaml),
        Ok(None) => Ok(written.to_string()),
        Err(e) => Err(format!("'{path}' of the run's tree: {e}")),
    }
}

/// The version of a host state a step applies, by its number and the
/// SHA-256 of its manifest (AEGIS ADR-157 Update
/// `host-state-from-the-cut-2026-12-22`, H4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostStatePin {
    pub version: i32,
    pub manifest_sha256: String,
}

impl HostStatePin {
    /// The pin of `state`: its version and its manifest's digest.
    pub fn of(state: &HostState) -> Self {
        Self {
            version: state.version,
            manifest_sha256: manifest_sha256(&state.manifest_yaml),
        }
    }

    /// Refuses, naming both, when `active` is not the pinned version.
    pub fn check(&self, active: &HostState) -> Result<(), String> {
        let now = Self::of(active);
        if now == *self {
            return Ok(());
        }
        Err(format!(
            "host state {} moved: this step registered version {} (SHA-256 {}), and version {} (SHA-256 {}) is active now; nothing was applied",
            active.name, self.version, self.manifest_sha256, now.version, now.manifest_sha256
        ))
    }
}

/// The SHA-256 of a stored manifest, lowercase hex: its version's digest.
pub fn manifest_sha256(manifest_yaml: &str) -> String {
    crate::domain::run_tree::sha256_hex(manifest_yaml.as_bytes())
}

/// Replace every occurrence of a secret's value in `v`, and of each line of
/// one, with `[secret NAME]`, so a report that echoes content (a file's diff,
/// an error) never carries it.
pub fn redact_secrets(v: &Value, secrets: &BTreeMap<String, String>) -> Value {
    let mut by_length: Vec<(&String, &str)> = secrets
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .flat_map(|(name, value)| {
            std::iter::once(value.as_str())
                .chain(lines_sought(value))
                .map(move |sought| (name, sought))
        })
        .collect();
    by_length.sort_by_key(|(_, sought)| std::cmp::Reverse(sought.len()));
    map_strings(v, &|s| {
        let mut s = s.to_string();
        for (name, sought) in &by_length {
            s = s.replace(sought, &format!("[secret {name}]"));
        }
        s
    })
}

impl HostStateSpec {
    pub fn security_context(&self) -> &str {
        self.security_context
            .as_deref()
            .unwrap_or(DEFAULT_HOST_CONTEXT)
    }

    /// The `state` argument of `host.apply`, with every `((vars.NAME))`,
    /// `((secret.NAME))` and `((platform.NAME))` replaced from `vars`,
    /// `secrets` (the values read for this run) and `platform` (its public
    /// values). Validation refuses a placeholder that names none of them.
    pub fn apply_state(
        &self,
        secrets: &BTreeMap<String, String>,
        platform: &crate::domain::platform_values::PlatformValues,
    ) -> Value {
        let render = |s: &str| {
            let mut out = String::with_capacity(s.len());
            let mut last = 0;
            for (range, scope, name) in placeholders(s) {
                out.push_str(&s[last..range.start]);
                let value = match scope {
                    "secret" => secrets.get(name),
                    _ => self.vars.get(name),
                };
                out.push_str(value.map(String::as_str).unwrap_or(&s[range.clone()]));
                last = range.end;
            }
            out.push_str(&s[last..]);
            out
        };
        serde_json::json!({
            "resources": crate::domain::platform_values::render(
                &map_strings(&Value::Array(self.resources.clone()), &render),
                platform,
            ),
            "continue_on_failure": self.continue_on_failure,
        })
    }

    /// What the state wrote of the resource `id`. The wait that an apply adds
    /// after a pod ([`crate::domain::pod_health::with_waits`]) runs with that
    /// pod's name, user and address.
    fn written(&self, id: &Value) -> Option<std::borrow::Cow<'_, serde_json::Map<String, Value>>> {
        use std::borrow::Cow;
        let by_id = |id: &str| {
            let mut all = self.resources.iter();
            all.find(|w| str_field(w, "id") == Some(id))
                .and_then(Value::as_object)
        };
        let id = id.as_str()?;
        if let Some(own) = by_id(id) {
            return Some(Cow::Borrowed(own));
        }
        let pod = by_id(crate::domain::pod_health::waits_for(id)?)?;
        if pod.get("kind").and_then(Value::as_str) != Some("pod") {
            return None;
        }
        let given = ["name", "user", "health_url"].iter();
        let given: Vec<&Value> = given.filter_map(|field| pod.get(*field)).collect();
        let wait = serde_json::json!({ "kind": "command", "run": given, "unless": given });
        wait.as_object().cloned().map(Cow::Owned)
    }

    /// Take from a host's `report` what only a version that a person approved
    /// may tell: how long its files are, and what its pods have now, but for
    /// their images, their network and whether a container is there and runs.
    /// Anybody may plan a state that names any path and any pod.
    pub fn without_what_a_host_holds(&self, report: &mut Value) {
        let told = report.get_mut("resources").and_then(Value::as_array_mut);
        for told in told.into_iter().flatten().filter(|t| t.is_object()) {
            if let Some(diff) = told["diff"].as_str() {
                told["diff"] = without_sizes(diff, "content differs", None).into();
            }
            let is_pod = self
                .written(&told["id"])
                .is_some_and(|w| w.get("kind").and_then(Value::as_str) == Some("pod"));
            let changes = told.get_mut("changes").filter(|_| is_pod);
            let changes = changes.and_then(Value::as_array_mut).into_iter().flatten();
            for change in changes.filter_map(Value::as_object_mut) {
                let what = change.get("what").and_then(Value::as_str);
                if !matches!(what, Some("image" | "network" | "container")) {
                    change.remove("from");
                }
            }
        }
    }

    /// Say beside each resource of `state`, as this spec was rendered with
    /// `secrets`, what a host may tell of it: `private`, the fields that hold a
    /// secret, and for a file's content `secret_lines`, the lines that do. Only
    /// the place is told. A host held other values before, which cannot be
    /// taken out of an answer here, so it sends neither side of such a line.
    /// `lines` is there only when it `may_name_lines`: which lines match tells
    /// whoever wrote the state what a file on the host holds.
    pub fn mark_for_report(
        &self,
        state: &mut Value,
        secrets: &BTreeMap<String, String>,
        may_name_lines: bool,
    ) {
        state["detailed"] = Value::Bool(true);
        let resources = state["resources"].as_array_mut();
        for r in resources.into_iter().flatten().filter(|r| r.is_object()) {
            let Some(written) = self.written(&r["id"]) else {
                // Not one the state wrote: marks that say "unsure".
                r["report"] = serde_json::json!({});
                continue;
            };
            let private: Vec<&String> = written
                .iter()
                .filter(|(_, field)| names_a_secret(field))
                .map(|(name, _)| name)
                .collect();
            let mut report = serde_json::json!({ "private": private });
            let content = written.get("content").and_then(Value::as_str);
            if let (Some(content), Some(sent)) = (content, str_field(r, "content")) {
                let (lines, held) = self.secret_lines(content, secrets);
                report["secret_lines"] = serde_json::json!(held);
                // A platform value of several lines would move the numbers.
                if may_name_lines && sent.lines().count() == lines {
                    report["lines"] = lines.into();
                }
            }
            r["report"] = report;
        }
    }

    /// Take out of a host's `report` the words that may tell a secret: a
    /// content's sizes, what a command runs, what a program said as it failed.
    /// An updated edge has done so itself; one that is not still sends them,
    /// and [`redact_secrets`] knows only today's values.
    pub fn keep_back(&self, report: &mut Value) {
        let told = report.get_mut("resources").and_then(Value::as_array_mut);
        for told in told.into_iter().flatten().filter(|t| t.is_object()) {
            let Some(written) = self.written(&told["id"]) else {
                if self.secrets.is_empty() {
                    continue;
                }
                let status = told["status"].as_str().unwrap_or("failed").to_string();
                *told = if told["id"] == "facts" && told.get("kind").is_none() {
                    let missing = "a fact that the state names is missing on this host";
                    serde_json::json!({ "id": "facts", "status": status, "diff": missing })
                } else {
                    serde_json::json!({ "id": "unknown", "status": status, "diff": status })
                };
                continue;
            };
            let kind = written.get("kind").and_then(Value::as_str).unwrap_or("");
            // Never in its kind's words when it changes.
            let quiet: &[&str] = match kind {
                "file" => &["content"],
                "pod" => &["spec"],
                "certificate" => &["role_id", "secret_id"],
                _ => &[],
            };
            let held: Vec<&str> = written
                .iter()
                .filter(|(_, field)| names_a_secret(field))
                .map(|(name, _)| name.as_str())
                .collect();
            if held.is_empty() {
                continue;
            }
            let whole = held.iter().any(|field| !quiet.contains(field));
            let words = told["diff"].as_str().unwrap_or_default();
            let kept = match told["status"].as_str() {
                // The edge took the words out itself and named the step.
                Some("failed") if told.get("failed_at").is_some() => continue,
                Some("failed") if whole || kind != "file" => {
                    "failed; its words are not shown, because it holds a secret".to_string()
                }
                Some("changed") if whole && kind == "command" => {
                    if words.starts_with("would run") {
                        "would run a command that holds a secret".to_string()
                    } else {
                        "ran".to_string()
                    }
                }
                Some("changed") if whole => "differs, holds a secret".to_string(),
                Some("ok") if whole => "in place".to_string(),
                _ if kind == "file" => without_sizes(
                    words,
                    "content differs, holds a secret",
                    Some("created, holds a secret"),
                ),
                _ => continue,
            };
            told["diff"] = Value::String(kept);
        }
    }

    /// How many lines `content` has once rendered, and the numbers of those
    /// that a secret's value stands on.
    fn secret_lines(
        &self,
        content: &str,
        secrets: &BTreeMap<String, String>,
    ) -> (usize, Vec<usize>) {
        let mut out = String::with_capacity(content.len());
        let mut held = std::collections::BTreeSet::new();
        let mut last = 0;
        for (range, scope, name) in placeholders(content) {
            out.push_str(&content[last..range.start]);
            let secret = scope == "secret";
            let value = if secret {
                secrets.get(name)
            } else {
                self.vars.get(name)
            };
            let first = out.matches('\n').count() + 1;
            out.push_str(value.map(String::as_str).unwrap_or(&content[range.clone()]));
            if secret {
                held.extend(first..=out.matches('\n').count() + 1);
            }
            last = range.end;
        }
        out.push_str(&content[last..]);
        (out.lines().count(), held.into_iter().collect())
    }

    /// Take out each resource whose check would use a secret's value. A
    /// secret changes without a new version of the state, so what such a
    /// check does is not fixed by the version. Each comes back with its place
    /// in the state's order, as a plan's answer reports it.
    pub fn take_secret_checks(&mut self) -> Vec<(usize, Value)> {
        let mut kept = Vec::new();
        let mut taken = Vec::new();
        for (i, r) in std::mem::take(&mut self.resources).into_iter().enumerate() {
            let fields = ["unless", "onlyif", "name", "user", "owner", "group"];
            let mut checked_by = fields.iter().filter_map(|k| r.get(k));
            if !checked_by.any(names_a_secret) {
                kept.push(r);
                continue;
            }
            taken.push((
                i,
                serde_json::json!({
                    "id": r["id"], "kind": r["kind"], "status": "not_checked",
                    "diff": "not checked: its check names a secret, which may have another value \
                             than when this version was applied",
                }),
            ));
        }
        self.resources = kept;
        taken
    }

    /// The state as a plan sends it, and the resources it leaves out, each
    /// with its place in the state's order as the plan's answer reports it.
    ///
    /// A plan asks nobody. So it carries no secret that only an apply uses,
    /// carries the others only when `secrets_approved`, and does not have a
    /// host read a device or a kernel file.
    pub fn plan_state(
        &self,
        secrets: &BTreeMap<String, String>,
        platform: &crate::domain::platform_values::PlatformValues,
        secrets_approved: bool,
    ) -> (Value, Vec<(usize, Value)>) {
        let mut state = self.apply_state(secrets, platform);
        let bare = self.apply_state(&BTreeMap::new(), platform);
        let rendered = match state["resources"].take() {
            Value::Array(resources) => resources,
            _ => Vec::new(),
        };
        let bare = bare["resources"].as_array().into_iter().flatten();
        let mut sent = Vec::new();
        let mut left_out = Vec::new();
        for (i, (mut r, bare)) in rendered.into_iter().zip(bare).enumerate() {
            for field in used_by_an_apply_only(bare) {
                if let Some(unresolved) = bare.get(field) {
                    r[*field] = unresolved.clone();
                }
            }
            let why = if let Some(path) = path_not_read(&r) {
                format!("not checked: a plan does not read {path}")
            } else if !secrets_approved && (r != *bare || waits_for_a_secret(&r)) {
                "not checked: it holds a secret, and this version is not approved yet for \
                 every host of its target"
                    .to_string()
            } else {
                sent.push(r);
                continue;
            };
            left_out.push((
                i,
                serde_json::json!({
                    "id": r["id"], "kind": r["kind"], "status": "not_checked", "diff": why,
                }),
            ));
        }
        state["resources"] = Value::Array(sent);
        (state, left_out)
    }

    /// The resources as a person may read them: variables filled in, and each
    /// secret as its `path#field`, never its value.
    pub fn told_resources(&self) -> Vec<serde_json::Map<String, Value>> {
        let named = |s: &str| {
            let mut out = String::with_capacity(s.len());
            let mut last = 0;
            for (range, scope, name) in placeholders(s) {
                out.push_str(&s[last..range.start]);
                match (scope, self.secrets.get(name), self.vars.get(name)) {
                    ("secret", Some(place), _) => {
                        out.push_str(&format!("[secret {}]", fill_vars(place, &self.vars)))
                    }
                    ("vars", _, Some(value)) => out.push_str(value),
                    _ => out.push_str(&s[range.clone()]),
                }
                last = range.end;
            }
            out.push_str(&s[last..]);
            out
        };
        let resources = self.resources.iter().map(|r| map_strings(r, &named));
        resources.filter_map(|r| r.as_object().cloned()).collect()
    }

    /// The secrets the state declares: each one's name, its `path#field`, and
    /// the ids of the resources that name it, in the state's order.
    pub fn secret_uses(&self) -> Vec<(&str, &str, Vec<&str>)> {
        self.secrets
            .iter()
            .map(|(secret, place)| {
                let names_it = |r: &&Value| {
                    let mut found = false;
                    each_string(r, &mut |s| {
                        found |= placeholders(s)
                            .iter()
                            .any(|(_, scope, name)| *scope == "secret" && name == secret);
                    });
                    found
                };
                let users = self.resources.iter().filter(names_it);
                let users = users.filter_map(|r| str_field(r, "id")).collect();
                (secret.as_str(), place.as_str(), users)
            })
            .collect()
    }

    /// The secrets the state declares, parsed.
    pub fn secret_refs(&self) -> Vec<(String, SecretRef)> {
        self.secrets
            .iter()
            .filter_map(|(name, r)| {
                SecretRef::parse(&fill_vars(r, &self.vars)).map(|r| (name.clone(), r))
            })
            .collect()
    }

    /// The state as `host` is given it, its own values among `vars`; itself
    /// when no host has any. None when others have and `host` has none.
    pub fn for_host(&self, host: &str) -> Option<Self> {
        let mut own = self.clone();
        if !self.host_vars.is_empty() {
            own.vars.extend(self.host_vars.get(host)?.clone());
            own.host_vars.clear();
        }
        Some(own)
    }

    /// `vars` as each host sees them.
    fn vars_of_hosts(&self) -> Vec<BTreeMap<String, String>> {
        if self.host_vars.is_empty() {
            return vec![self.vars.clone()];
        }
        let own = self.host_vars.values();
        own.map(|own| {
            let mut vars = self.vars.clone();
            vars.extend(own.clone());
            vars
        })
        .collect()
    }

    /// What is wrong with `host_vars`, and for which hosts, by their numbers.
    fn host_vars_problems(&self) -> Vec<String> {
        type Own = BTreeMap<String, String>;
        let hosts = &self.host_vars;
        let Some(first) = hosts.values().next() else {
            return Vec::new();
        };
        let is_a_node = |host: &str, _: &Own| {
            uuid::Uuid::parse_str(host).is_ok_and(|id| id.to_string() == host)
        };
        let has_the_names = |_: &str, own: &Own| own.keys().eq(first.keys());
        let is_named_well = |_: &str, own: &Own| own.keys().all(|name| ident_ok(name));
        let shares_none = |_: &str, own: &Own| !own.keys().any(|name| self.vars.contains_key(name));
        let is_plain = |_: &str, own: &Own| !own.values().any(|value| value.contains("(("));
        [
            (
                unfit(hosts, is_a_node),
                "a host is named by an edge's node id",
            ),
            (
                unfit(hosts, has_the_names),
                "every host must have the same names",
            ),
            (
                unfit(hosts, is_named_well),
                "each name must be letters, digits and '_', not starting with a digit",
            ),
            (unfit(hosts, shares_none), "a name is also in spec.vars"),
            (unfit(hosts, is_plain), "each value must be a plain value"),
        ]
        .into_iter()
        .filter_map(|(which, rule)| Some(format!("spec.host_vars: {rule} ({})", which?)))
        .collect()
    }
}

/// The fields of `r` that only an apply uses: what a command runs, and the
/// credentials a certificate is issued with.
fn used_by_an_apply_only(r: &Value) -> &'static [&'static str] {
    match str_field(r, "kind") {
        Some("command") => &["run"],
        Some("certificate") => &["role_id", "secret_id"],
        _ => &[],
    }
}

/// The path a check of `r` would read although it is, or may become on the
/// host, a device or a kernel file.
fn path_not_read(r: &Value) -> Option<&str> {
    let fields: &[&str] = match str_field(r, "kind") {
        Some("file") if str_field(r, "state") != Some("absent") => &["path"],
        Some("certificate") => &["cert_path", "key_path"],
        _ => &[],
    };
    let mut paths = fields.iter().filter_map(|k| str_field(r, k));
    paths.find(|path| !is_a_files_path(path))
}

/// Whether `path` is absolute, stays where it says, and is not under `/dev`,
/// `/proc` or `/sys`. A fact is rendered on the host, so it may not choose the
/// first directory or climb.
fn is_a_files_path(path: &str) -> bool {
    let names_a_fact = path.contains("((facts.");
    let mut parts = path.split('/').filter(|p| !p.is_empty() && *p != ".");
    let climbs = parts.clone().any(|p| p == "..") || (names_a_fact && path.contains(".."));
    path.starts_with('/')
        && !climbs
        && parts
            .next()
            .is_some_and(|top| !matches!(top, "dev" | "proc" | "sys") && !top.contains("((facts."))
}

fn str_field<'a>(r: &'a Value, k: &str) -> Option<&'a str> {
    r.get(k).and_then(Value::as_str)
}

impl HostStateManifest {
    /// Parse and validate a manifest. Every problem is reported, not just
    /// the first, so an author or an agent fixes them in one pass.
    pub fn parse(yaml: &str) -> Result<Self, Vec<String>> {
        let manifest = Self::from_yaml(yaml).map_err(|e| vec![e])?;
        let problems = manifest.problems();
        if problems.is_empty() {
            Ok(manifest)
        } else {
            Err(problems)
        }
    }

    /// Read a manifest without validating it. Through JSON values: a
    /// target is written as a map, `{ Selector: { tags: [ { Has: vm } ] } }`,
    /// which serde_yaml reads only as a YAML tag (`!Selector`).
    pub fn from_yaml(yaml: &str) -> Result<Self, String> {
        manifest_reading::read(yaml, &SHAPE)
    }

    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if self.api_version != "100monkeys.ai/v1" {
            p.push("apiVersion must be 100monkeys.ai/v1".into());
        }
        if self.kind != "HostState" {
            p.push("kind must be HostState".into());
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
        if self.spec.resources.is_empty() {
            p.push("spec.resources must name at least one resource".into());
        }
        for (field, map) in [("vars", &self.spec.vars), ("secrets", &self.spec.secrets)] {
            if let Some(which) = unfit(map, |name, _| ident_ok(name)) {
                p.push(format!(
                    "spec.{field}: each name must be letters, digits and '_', not starting with a digit ({which})"
                ));
            }
        }
        p.extend(self.spec.host_vars_problems());
        p.extend(crate::domain::pod_health::problems(&self.spec.resources));
        let vars_of_hosts = self.spec.vars_of_hosts();
        let is_a_reference = |_: &str, reference: &String| {
            vars_of_hosts
                .iter()
                .all(|vars| SecretRef::parse(&fill_vars(reference, vars)).is_some())
        };
        if let Some(which) = unfit(&self.spec.secrets, is_a_reference) {
            p.push(format!(
                "spec.secrets: each value must be path#field, the path under host-states/ (segments of letters, digits, '-', '_', '.'; no '..') ({which})"
            ));
        }
        p.extend(crate::domain::platform_values::problems(
            &self.spec.resources,
        ));
        for (i, resource) in self.spec.resources.iter().enumerate() {
            let (mut no_var, mut no_secret) = (false, false);
            each_string(resource, &mut |s| {
                for (_, scope, name) in placeholders(s) {
                    if scope == "secret" {
                        no_secret |= !self.spec.secrets.contains_key(name);
                    } else {
                        no_var |= !vars_of_hosts.iter().any(|vars| vars.contains_key(name));
                    }
                }
            });
            for (undeclared, scope, field) in
                [(no_var, "vars", "vars"), (no_secret, "secret", "secrets")]
            {
                if undeclared {
                    p.push(format!(
                        "spec.resources[{i}] uses a (({scope}.NAME)) that spec.{field} does not declare"
                    ));
                }
            }
        }
        let mut seen = std::collections::HashMap::<String, usize>::new();
        for (i, r) in self.spec.resources.iter().enumerate() {
            let at = format!("spec.resources[{i}]");
            if !r.is_object() {
                p.push(format!("{at} must be an object"));
                continue;
            }
            match str_field(r, "id") {
                Some(id) if !id.is_empty() => {
                    if let Some(first) = seen.get(id) {
                        p.push(format!(
                            "{at}: duplicate id, which spec.resources[{first}] has too"
                        ));
                    } else {
                        seen.insert(id.to_string(), i);
                    }
                    if id.contains("((") {
                        p.push(format!(
                            "{at}: id holds a placeholder; an id is written out"
                        ));
                    }
                }
                _ => p.push(format!("{at} needs an id")),
            }
            let kind = str_field(r, "kind").unwrap_or("");
            if !RESOURCE_KINDS.contains(&kind) {
                p.push(format!(
                    "{at}: kind must be one of {}",
                    RESOURCE_KINDS.join(", ")
                ));
                continue;
            }
            let need = |fields: &[&str], p: &mut Vec<String>| {
                for f in fields {
                    if r.get(*f).is_none() {
                        p.push(format!("{at} ({kind}) needs {f}"));
                    }
                }
            };
            if r.get("content_from").is_some() {
                p.push(format!(
                    "{at}: content_from names a file of a deploy's tree, which only a host_state_apply with `path` reads; give the text itself as content"
                ));
            }
            p.extend(fields::problems(&at, kind, r));
            let absent = str_field(r, "state") == Some("absent");
            match kind {
                "file" => {
                    need(&["path"], &mut p);
                    if !absent && r.get("content").is_none() {
                        p.push(format!("{at} (file) needs content, or state: absent"));
                    }
                }
                "directory" => need(&["path"], &mut p),
                "package" | "service" | "user" | "group" => need(&["name"], &mut p),
                "sysctl" => need(&["key", "value"], &mut p),
                "firewall" => need(&["rule"], &mut p),
                "pod" => {
                    need(&["name", "spec", "user"], &mut p);
                    // A fixed address, for a pod something else pins (AEGIS
                    // DEC-132 clause 13).
                    if r.get("ip").is_some() && str_field(r, "network").is_none() {
                        p.push(format!(
                            "{at} (pod): ip must be one IPv4 address, beside a network"
                        ));
                    }
                }
                "command" => {
                    need(&["run"], &mut p);
                    let guards = ["creates", "unless", "onlyif"];
                    let guarded = guards.iter().any(|g| r.get(*g).is_some());
                    // None: it holds something else, which `fields` refuses.
                    let read = r.get("read").map_or(Some(false), Value::as_bool);
                    if read == Some(true) {
                        if guarded {
                            p.push(format!(
                                "{at} (command) is a read, which takes no creates, unless or onlyif"
                            ));
                        }
                    } else if read == Some(false) && !guarded {
                        p.push(format!(
                            "{at} (command) needs creates, unless or onlyif, so it is idempotent"
                        ));
                    }
                }
                // A leaf from OpenBao's PKI engine (zaru ITEM-1549 v3): the
                // edge asks the one role with its own AppRole and writes the
                // pair 0600.
                "certificate" => {
                    need(
                        &[
                            "pki",
                            "openbao",
                            "role_id",
                            "secret_id",
                            "common_name",
                            "cert_path",
                            "key_path",
                        ],
                        &mut p,
                    );
                    if let Some(pki) = str_field(r, "pki") {
                        if !pki_issue_path_ok(pki) {
                            p.push(format!(
                                "{at} (certificate): pki must be <mount>/issue/<role>"
                            ));
                        }
                    }
                    for k in ["role_id", "secret_id"] {
                        if str_field(r, k).is_some_and(|v| !one_secret_placeholder(v)) {
                            p.push(format!(
                                "{at} (certificate): {k} must be one ((secret.NAME)), never a literal"
                            ));
                        }
                    }
                    if r.get("mode").is_some() {
                        p.push(format!(
                            "{at} (certificate): a certificate is always written 0600; it takes no mode"
                        ));
                    }
                    // A key for a rootless container's own user (zaru
                    // ITEM-1549 v6): the edge maps the id through owner's
                    // /etc/subuid range.
                    if r.get("container_uid").is_some() && str_field(r, "owner").is_none() {
                        p.push(format!(
                            "{at} (certificate): container_uid needs owner, the user whose rootless containers it is in"
                        ));
                    }
                }
                _ => {}
            }
            if let Some(w) = r.get("watch") {
                if !matches!(kind, "service" | "pod" | "command") {
                    p.push(format!(
                        "{at}: only a service, a pod or a command may watch other resources"
                    ));
                } else if let Some(ids) = w.as_array() {
                    for id in ids.iter().filter_map(Value::as_str) {
                        if !seen.contains_key(id) {
                            p.push(format!("{at}: watches an id that no earlier resource has"));
                        }
                    }
                }
            }
        }
        p
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostStateStatus {
    Active,
    Archived,
}

impl HostStateStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Archived => "archived",
        }
    }
}

/// One stored version of a tenant's host state.
#[derive(Debug, Clone, Serialize)]
pub struct HostState {
    pub id: uuid::Uuid,
    pub tenant_id: TenantId,
    pub name: String,
    pub version: i32,
    pub status: HostStateStatus,
    pub manifest_yaml: String,
    pub manifest: HostStateManifest,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

#[async_trait::async_trait]
pub trait HostStateRepository: Send + Sync {
    /// Store `manifest` as the next version of its name in `tenant`, the new
    /// active one, archiving the version before it.
    async fn save_version(
        &self,
        tenant: &TenantId,
        manifest_yaml: &str,
        manifest: &HostStateManifest,
        created_by: &str,
    ) -> Result<HostState, RepositoryError>;
    /// The active version of a name.
    async fn get_active(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Option<HostState>, RepositoryError>;
    /// One version of a name, active or not.
    async fn get_version(
        &self,
        tenant: &TenantId,
        name: &str,
        version: i32,
    ) -> Result<Option<HostState>, RepositoryError>;
    /// Every stored version of a name, the newest first, as it was
    /// registered; none for a name that never was.
    async fn list_versions(
        &self,
        tenant: &TenantId,
        name: &str,
    ) -> Result<Vec<crate::domain::state_versions::StateVersion>, RepositoryError>;
    /// A tenant's active host states, by name.
    async fn list_active(&self, tenant: &TenantId) -> Result<Vec<HostState>, RepositoryError>;
    /// Archive the active version of a name; `false` when there is none.
    async fn archive(&self, tenant: &TenantId, name: &str) -> Result<bool, RepositoryError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: HostState
metadata: { name: chrony }
spec:
  target: All
  resources:
    - { id: pkg, kind: package, name: chrony }
    - { id: conf, kind: file, path: /etc/chrony/conf.d/pool.conf, content: "pool x\n" }
    - { id: svc, kind: service, name: chrony, enabled: true, running: true, watch: [conf] }
"#;

    #[test]
    fn a_valid_manifest_parses() {
        let m = HostStateManifest::parse(OK).expect("valid");
        assert_eq!(m.spec.security_context(), "host-admin");
        assert_eq!(
            m.spec.apply_state(&BTreeMap::new(), &Default::default())["resources"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    const PER_HOST: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: HostState
metadata: { name: core }
spec:
  target: All
  vars: { port: "8080" }
  host_vars:
    "00000000-0000-0000-0000-000000000001": { member_name: one, builds: "null" }
    "00000000-0000-0000-0000-000000000002": { member_name: two, builds: "all" }
  secrets:
    role: "((vars.member_name))/core#role_id"
  resources:
    - { id: conf, kind: file, path: /srv/core.yaml, content: "((vars.member_name)):((vars.port))" }
"#;

    /// Each host has its own values, in the text and in a secret's path.
    #[test]
    fn a_host_is_given_its_own_values_beside_the_ones_all_share() {
        let spec = HostStateManifest::parse(PER_HOST).expect("valid").spec;
        for (n, member) in [(1, "one"), (2, "two")] {
            let own = spec
                .for_host(&format!("00000000-0000-0000-0000-00000000000{n}"))
                .expect("it has an entry");
            let state = own.apply_state(&BTreeMap::new(), &Default::default());
            assert_eq!(state["resources"][0]["content"], format!("{member}:8080"));
            assert_eq!(own.secret_refs()[0].1.path, format!("{member}/core"));
        }
        assert!(spec
            .for_host("00000000-0000-0000-0000-000000000003")
            .is_none());
        let shared = HostStateManifest::parse(OK).unwrap().spec;
        assert_eq!(shared.for_host("any").as_ref(), Some(&shared));
    }

    /// A secret is told by the place it is read from for that host.
    #[test]
    fn a_hosts_own_secret_is_told_by_that_hosts_place() {
        let yaml = PER_HOST.replace("((vars.port))", "((secret.role))");
        let spec = HostStateManifest::parse(&yaml).expect("valid").spec;
        let own = spec
            .for_host("00000000-0000-0000-0000-000000000001")
            .expect("it has an entry");
        assert_eq!(
            own.told_resources()[0]["content"],
            "one:[secret one/core#role_id]"
        );
    }

    #[test]
    fn values_per_host_that_differ_in_name_repeat_a_shared_one_or_break_a_path_are_refused() {
        for (from, to, needle) in [
            (", builds: \"all\"", "", "the same names"),
            (
                "port: \"8080\"",
                "port: \"8080\", builds: x",
                "also in spec.vars",
            ),
            (
                "member_name: two",
                "member_name: ../two",
                "must be path#field",
            ),
            (
                "member_name: two",
                "member_name: \"((secret.role))\"",
                "a plain value",
            ),
            ("-000000000002\"", "-2\"", "an edge's node id"),
            (
                "((vars.port))",
                "((vars.nope))",
                "uses a ((vars.NAME)) that spec.vars does not declare",
            ),
        ] {
            assert!(PER_HOST.contains(from), "{from}");
            let all = HostStateManifest::parse(&PER_HOST.replace(from, to))
                .unwrap_err()
                .join("\n");
            assert!(all.contains(needle), "{needle:?} is not in:\n{all}");
        }
    }

    #[test]
    fn every_problem_is_reported_at_once() {
        let bad = r#"
apiVersion: 100monkeys.ai/v1
kind: HostState
metadata: { name: Bad_Name }
spec:
  target: All
  resources:
    - { id: a, kind: command, run: [true] }
    - { id: a, kind: mystery }
    - { id: b, kind: file, path: /x }
    - { id: c, kind: service, name: x, watch: [later] }
"#;
        let problems = HostStateManifest::parse(bad).unwrap_err();
        let all = problems.join("\n");
        for needle in [
            "metadata.name",
            "idempotent",
            "duplicate id",
            "kind must be one of",
            "needs content",
            "watches an id that no earlier resource has",
        ] {
            assert!(all.contains(needle), "missing {needle:?} in:\n{all}");
        }
    }

    /// A command marked as a read needs no guard, since it changes nothing,
    /// and takes none: a guard would leave it with no answer.
    #[test]
    fn a_read_needs_no_guard_and_takes_none() {
        let state = |command: &str| {
            format!(
                "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: look }}\n\
                 spec:\n  target: All\n  resources:\n    - {{ id: a, kind: command, {command} }}\n"
            )
        };
        HostStateManifest::parse(&state("run: [uptime], read: true")).expect("a read is valid");
        for (command, needle) in [
            ("run: [uptime], read: false", "idempotent"),
            ("run: [uptime], read: true, unless: [\"false\"]", "takes no"),
            ("run: [uptime], read: yes-please", "true or false"),
        ] {
            let problems = HostStateManifest::parse(&state(command)).unwrap_err();
            assert!(
                problems.join("\n").contains(needle),
                "{command}: {problems:?}"
            );
        }
    }

    /// A read's answer goes the way of every other word in a report.
    #[test]
    fn a_secret_in_a_reads_answer_is_masked() {
        let report = serde_json::json!({ "resources": [
            { "id": "look", "status": "ok", "output": "login app\nkey line-1\nline-2\n" },
        ]});
        let secrets = BTreeMap::from([("DB".to_string(), "line-1\nline-2".to_string())]);
        assert_eq!(
            redact_secrets(&report, &secrets)["resources"][0]["output"],
            "login app\nkey [secret DB]\n"
        );
    }

    /// A host keeps the end of a long error, so a value of several lines can
    /// arrive without its beginning.
    #[test]
    fn a_value_of_several_lines_is_masked_without_its_beginning_too() {
        let value = "canary-first\ncanary-second\ncanary-third\nab\n";
        let secrets = BTreeMap::from([
            ("KEY".to_string(), value.to_string()),
            ("PIN".to_string(), "907".to_string()),
        ]);
        for (error, left) in [
            (format!("{value}failed"), "[secret KEY]failed"),
            (
                format!("{}failed", &value["canary-f".len()..]),
                "irst\n[secret KEY]\n[secret KEY]\nab\nfailed",
            ),
            // A short value is masked whole, as before.
            ("pin 907".to_string(), "pin [secret PIN]"),
        ] {
            assert_eq!(redact_secrets(&Value::String(error), &secrets), left);
        }
    }

    const WITH_SECRETS: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: HostState
metadata:
  name: api
spec:
  target: All
  vars:
    port: "8080"
  secrets:
    db: "api/db#password"
  resources:
    - id: env
      kind: file
      path: /etc/api.env
      content: "PORT=((vars.port))\nDB_PASSWORD=(( secret.db ))\n"
"#;

    /// ADR-157 D2: a state names a secret by path; apply_state fills it in
    /// for the run, and the stored state carries only the name.
    #[test]
    fn a_secret_is_rendered_for_the_run_and_never_stored() {
        let m = HostStateManifest::parse(WITH_SECRETS).expect("valid");
        assert!(!serde_json::to_string(&m).unwrap().contains("s3cr3t"));
        let mut values = BTreeMap::new();
        values.insert("db".to_string(), "s3cr3t".to_string());
        let state = m.spec.apply_state(&values, &Default::default());
        assert_eq!(
            state["resources"][0]["content"],
            "PORT=8080\nDB_PASSWORD=s3cr3t\n"
        );
        assert_eq!(
            m.spec.secret_refs()[0].1,
            SecretRef {
                path: "api/db".into(),
                field: "password".into()
            }
        );
    }

    /// A host is told which fields and which lines of a file hold a secret, by
    /// place alone, and that lines may be named only when they may.
    #[test]
    fn a_host_is_told_where_a_secret_is_and_whether_lines_may_be_named() {
        let m = HostStateManifest::parse(WITH_SECRETS).expect("valid");
        for (value, held) in [("s3cr3t", vec![2]), ("two\nlines", vec![2, 3])] {
            let values = BTreeMap::from([("db".to_string(), value.to_string())]);
            let mut state = m.spec.apply_state(&values, &Default::default());
            m.spec.mark_for_report(&mut state, &values, true);
            assert_eq!(state["detailed"], true);
            let report = &state["resources"][0]["report"];
            assert_eq!(report["private"], serde_json::json!(["content"]));
            assert_eq!(report["secret_lines"], serde_json::json!(held));
            assert_eq!(report["lines"], held.len() + 1);
            m.spec.mark_for_report(&mut state, &values, false);
            assert!(state["resources"][0]["report"].get("lines").is_none());
        }
    }

    /// An edge that is not updated sends sizes, a command's words and a
    /// program's last line. None of them is kept for a resource with a secret.
    #[test]
    fn the_words_of_a_resource_with_a_secret_are_not_kept() {
        let mut m = HostStateManifest::parse(WITH_SECRETS).expect("valid");
        m.spec.resources.extend([
            serde_json::json!({ "id": "run", "kind": "command", "run": ["x", "((secret.db))"], "creates": "/a" }),
            serde_json::json!({ "id": "plain", "kind": "command", "run": ["x"], "creates": "/a" }),
            serde_json::json!({ "id": "key", "kind": "sysctl", "key": "a.b", "value": "((secret.db))" }),
        ]);
        let failure = "failed; its words are not shown, because it holds a secret";
        for (id, status, sent, kept) in [
            (
                "env",
                "changed",
                "content 9 -> 12 bytes; mode 644 -> 600",
                "content differs, holds a secret; mode 644 -> 600",
            ),
            (
                "env",
                "changed",
                "created (12 bytes)",
                "created, holds a secret",
            ),
            ("env", "failed", "no user app", "no user app"),
            (
                "run",
                "changed",
                "would run x 'old value'",
                "would run a command that holds a secret",
            ),
            ("run", "changed", "ran", "ran"),
            ("run", "failed", "bad old value", failure),
            ("plain", "failed", "no x", "no x"),
            (
                "key",
                "changed",
                "a.b old -> new",
                "differs, holds a secret",
            ),
            ("key", "failed", "cannot set old", failure),
            ("key", "ok", "in place", "in place"),
        ] {
            let mut report =
                serde_json::json!({ "resources": [{ "id": id, "status": status, "diff": sent }] });
            m.spec.keep_back(&mut report);
            assert_eq!(
                report["resources"][0]["diff"], kept,
                "{id} {status}: {sent}"
            );
        }
        // An updated edge answers `failed_at` once it took the words out.
        let told = "failed at its command, exit code 1; its words are not shown, because it holds a secret";
        let mut report = serde_json::json!({ "resources": [{
            "id": "run", "status": "failed", "diff": told,
            "failed_at": { "step": "its command", "exit_code": 1 },
        }]});
        m.spec.keep_back(&mut report);
        assert_eq!(report["resources"][0]["diff"], told);
    }

    /// A rendered id is not found again, so nothing could be kept back for it.
    #[test]
    fn an_id_with_a_placeholder_is_refused_and_an_unknown_one_tells_its_status_only() {
        for name in ["secret.db", "vars.port", "facts.host"] {
            let bad = WITH_SECRETS.replace("- id: env", &format!("- id: \"env-(({name}))\""));
            let problems = HostStateManifest::parse(&bad).unwrap_err();
            assert!(
                problems.iter().any(|p| p.contains("placeholder")),
                "{problems:?}"
            );
        }
        let mut m = HostStateManifest::parse(WITH_SECRETS).expect("valid");
        m.spec.resources[0]["id"] = serde_json::json!("env-((secret.db))");
        let values = BTreeMap::from([("db".to_string(), "s3cr3t".to_string())]);
        let mut state = m.spec.apply_state(&values, &Default::default());
        m.spec.mark_for_report(&mut state, &values, true);
        // Marks nobody can read: the edge tells only that it changed.
        assert_eq!(state["resources"][0]["report"], serde_json::json!({}));
        let mut report = serde_json::json!({ "resources": [
            { "id": "env-old", "kind": "file", "status": "changed", "diff": "content 1 -> 2 bytes",
              "changes": [{ "what": "line", "to": "old" }] },
            { "id": "facts", "status": "failed", "diff": "facts.a" },
        ]});
        m.spec.keep_back(&mut report);
        assert_eq!(
            report["resources"],
            serde_json::json!([
                { "id": "unknown", "status": "changed", "diff": "changed" },
                { "id": "facts", "status": "failed", "diff": "a fact that the state names is missing on this host" },
            ])
        );
    }

    /// The wait an apply adds after a pod is told in its own words, unless what
    /// it runs holds a secret.
    #[test]
    fn a_pods_wait_says_why_although_the_state_holds_a_secret() {
        let why = "pod core is not healthy after 300 s: it has no container";
        for (user, held) in [("aegis", false), ("((secret.db))", true)] {
            let mut m = HostStateManifest::parse(WITH_SECRETS).expect("valid");
            m.spec.resources.push(serde_json::json!({
                "id": "core", "kind": "pod", "name": "core", "user": user, "spec": "kind: Pod",
            }));
            let values = BTreeMap::from([("db".to_string(), "s3cr3t".to_string())]);
            let rendered = m.spec.apply_state(&values, &Default::default());
            let mut state = crate::domain::pod_health::with_waits(rendered);
            m.spec.mark_for_report(&mut state, &values, true);
            let wait = &state["resources"][2];
            assert_eq!(wait["id"], "core:healthy");
            let private = if held {
                serde_json::json!(["run", "unless"])
            } else {
                serde_json::json!([])
            };
            assert_eq!(wait["report"], serde_json::json!({ "private": private }));

            let mut report = serde_json::json!({ "resources": [
                { "id": "core:healthy", "kind": "command", "status": "failed", "diff": why },
            ]});
            m.spec.keep_back(&mut report);
            let told = &report["resources"][0];
            assert_eq!(told["id"], "core:healthy");
            assert_eq!(told["diff"] == why, !held, "{told}");
        }
    }

    /// A report that echoes a secret's value carries its name instead.
    #[test]
    fn a_report_never_carries_a_secret_value() {
        let mut values = BTreeMap::new();
        values.insert("db".to_string(), "s3cr3t".to_string());
        let report = serde_json::json!({"results": [{"diff": "+DB_PASSWORD=s3cr3t", "error": "bad s3cr3t"}]});
        let clean = redact_secrets(&report, &values).to_string();
        assert!(!clean.contains("s3cr3t"), "{clean}");
        assert!(clean.contains("[secret db]"));
    }

    /// An undeclared placeholder and a path that climbs out of
    /// host-states/ are refused.
    #[test]
    fn undeclared_placeholders_and_escaping_paths_are_refused() {
        let bad = WITH_SECRETS
            .replace("api/db#password", "../c/x#password")
            .replace("((vars.port))", "((vars.nope))");
        let problems = HostStateManifest::parse(&bad).unwrap_err();
        assert!(
            problems.iter().any(|p| p.contains("spec.secrets")),
            "{problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("((vars.NAME))")),
            "{problems:?}"
        );
        for refused in ["/abs#f", "a/../b#f", "a#", "#f", "a b#f", "a#f.g"] {
            assert!(SecretRef::parse(refused).is_none(), "{refused}");
        }
    }

    /// A selector in a manifest names only what it matches on.
    #[test]
    fn a_selector_names_only_its_tags() {
        let yaml = WITH_SECRETS.replace(
            "target: All",
            "target: { Selector: { tags: [ { Has: vm } ] } }",
        );
        let m = HostStateManifest::parse(&yaml).expect("a short selector parses");
        assert!(matches!(
            m.spec.target,
            crate::domain::edge::EdgeTarget::Selector(_)
        ));
    }

    /// A deploy sets a var as the state's next version; the same value again
    /// stores nothing.
    #[test]
    fn vars_are_set_as_a_new_manifest_and_unchanged_ones_store_nothing() {
        let mut tag = BTreeMap::new();
        tag.insert("port".to_string(), "9090".to_string());
        let next = with_vars(WITH_SECRETS, &tag).unwrap().expect("a change");
        let m = HostStateManifest::parse(&next).expect("still valid");
        assert_eq!(m.spec.vars["port"], "9090");
        assert_eq!(m.spec.secrets["db"], "api/db#password");
        assert!(with_vars(&next, &tag).unwrap().is_none());
    }

    /// AEGIS ADR-157 Update `host-state-from-the-cut-2026-12-22`, H3: the
    /// file of the run's tree is registered as written, with the step's
    /// `vars` set, and only when it is a valid state of the step's name.
    #[test]
    fn a_tree_file_is_registered_as_written_with_the_steps_vars() {
        let path = "host-states/api.yaml";
        let none = BTreeMap::new();
        assert_eq!(
            manifest_from_tree("api", path, WITH_SECRETS.as_bytes(), &none).unwrap(),
            WITH_SECRETS
        );
        let mut port = BTreeMap::new();
        port.insert("port".to_string(), "9090".to_string());
        let set = manifest_from_tree("api", path, WITH_SECRETS.as_bytes(), &port).unwrap();
        assert_eq!(
            HostStateManifest::parse(&set).unwrap().spec.vars["port"],
            "9090"
        );

        let other = manifest_from_tree("web", path, WITH_SECRETS.as_bytes(), &none).unwrap_err();
        assert!(other.contains(path) && other.contains("\"web\""), "{other}");
        let invalid = manifest_from_tree("api", path, b"kind: HostState\n", &none).unwrap_err();
        assert!(invalid.contains(path), "{invalid}");
        let binary = manifest_from_tree("api", path, &[0xff, 0xfe], &none).unwrap_err();
        assert!(binary.contains("UTF-8"), "{binary}");
    }

    /// The same Update, H4: a step's pin holds the version it registered by
    /// its number and digest; any other active version is refused, naming
    /// both.
    #[test]
    fn a_pin_refuses_any_version_but_its_own() {
        let state = |version: i32, yaml: &str| HostState {
            id: uuid::Uuid::nil(),
            tenant_id: TenantId::consumer(),
            name: "api".to_string(),
            version,
            status: HostStateStatus::Active,
            manifest_yaml: yaml.to_string(),
            manifest: HostStateManifest::parse(yaml).unwrap(),
            created_by: "user-1".to_string(),
            created_at: chrono::Utc::now(),
        };
        let pin = HostStatePin::of(&state(2, WITH_SECRETS));
        assert_eq!(pin.version, 2);
        assert_eq!(pin.manifest_sha256, manifest_sha256(WITH_SECRETS));
        assert_eq!(pin.check(&state(2, WITH_SECRETS)), Ok(()));
        let next = WITH_SECRETS.replace("8080", "9090");
        let moved = pin.check(&state(3, &next)).unwrap_err();
        assert!(
            moved.contains("version 2")
                && moved.contains("version 3")
                && moved.contains("nothing was applied"),
            "{moved}"
        );
    }

    /// A pod's leaf certificate from OpenBao's PKI engine (zaru ITEM-1549
    /// v3): a `certificate` names the one PKI role it issues from, where the
    /// edge reaches OpenBao, its AppRole as declared secrets, and where the
    /// pair is written. A pod may watch it, so a new leaf replaces the pod.
    const WITH_CERTIFICATE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: HostState
metadata:
  name: seal-gateway-pod
spec:
  target: All
  secrets:
    pki_role_id: "fleet-node-1/seal-gateway/pki-approle#role_id"
    pki_secret_id: "fleet-node-1/seal-gateway/pki-approle#secret_id"
  resources:
    - id: tls
      kind: certificate
      pki: pki-cluster/issue/seal-gateway
      openbao: "http://127.0.0.1:8200"
      role_id: "((secret.pki_role_id))"
      secret_id: "((secret.pki_secret_id))"
      common_name: aegis-seal-gateway
      cert_path: /srv/tls/seal-gateway.crt
      key_path: /srv/tls/seal-gateway.key
      owner: aegis
    - id: pod
      kind: pod
      name: aegis-seal-gateway
      user: aegis
      spec: "kind: Pod"
      watch: [tls]
"#;

    #[test]
    fn a_certificate_from_a_pki_role_validates_and_a_pod_may_watch_it() {
        assert!(RESOURCE_KINDS.contains(&"certificate"));
        HostStateManifest::parse(WITH_CERTIFICATE).expect("valid");
    }

    #[test]
    fn a_certificate_missing_a_field_naming_another_endpoint_or_a_literal_credential_is_refused() {
        let missing = WITH_CERTIFICATE.replace("      key_path: /srv/tls/seal-gateway.key\n", "");
        let all = HostStateManifest::parse(&missing).unwrap_err().join("\n");
        assert!(all.contains("(certificate) needs key_path"), "{all}");

        let literal = WITH_CERTIFICATE.replace("\"((secret.pki_secret_id))\"", "\"9d2c-literal\"");
        let all = HostStateManifest::parse(&literal).unwrap_err().join("\n");
        assert!(
            all.contains("secret_id must be one ((secret.NAME))"),
            "{all}"
        );

        for pki in [
            "pki-cluster/sign/seal-gateway",
            "pki-cluster/issue",
            "../issue/x",
            "pki-cluster/issue/a/b",
        ] {
            let bad = WITH_CERTIFICATE.replace("pki-cluster/issue/seal-gateway", pki);
            let all = HostStateManifest::parse(&bad).unwrap_err().join("\n");
            assert!(all.contains("must be <mount>/issue/<role>"), "{pki}: {all}");
        }

        let mode = WITH_CERTIFICATE.replace(
            "      owner: aegis\n    - id: pod",
            "      owner: aegis\n      mode: \"0644\"\n    - id: pod",
        );
        let all = HostStateManifest::parse(&mode).unwrap_err().join("\n");
        assert!(
            all.contains("a certificate is always written 0600"),
            "{all}"
        );
    }

    /// AEGIS DEC-132 clause 13: a pod may have one fixed address.
    #[test]
    fn a_pods_fixed_address_is_one_ipv4_address_on_a_named_network() {
        let with = |fields: &str| {
            WITH_CERTIFICATE.replace(
                "      spec: \"kind: Pod\"\n",
                &format!("      spec: \"kind: Pod\"\n{fields}"),
            )
        };
        HostStateManifest::parse(&with(
            "      network: aegis-network\n      ip: 10.89.0.253\n",
        ))
        .expect("valid");
        for bad in [
            "      ip: 10.89.0.253\n",
            "      network: aegis-network\n      ip: 10.89.0.0/24\n",
            "      network: aegis-network\n      ip: \"*\"\n",
            "      network: aegis-network\n      ip: \"\"\n",
            "      network: aegis-network\n      ip: 10\n",
        ] {
            let all = HostStateManifest::parse(&with(bad)).unwrap_err().join("\n");
            assert!(all.contains("ip must be one IPv4 address"), "{bad}: {all}");
        }
    }

    #[test]
    fn only_a_service_a_pod_or_a_command_may_watch() {
        let bad = WITH_CERTIFICATE.replace(
            "      owner: aegis\n    - id: pod",
            "      owner: aegis\n    - { id: d, kind: directory, path: /srv/x, watch: [tls] }\n    - id: pod",
        );
        let all = HostStateManifest::parse(&bad).unwrap_err().join("\n");
        assert!(
            all.contains("only a service, a pod or a command may watch"),
            "{all}"
        );
        let command = bad.replace(
            "{ id: d, kind: directory, path: /srv/x, watch: [tls] }",
            "{ id: d, kind: command, run: [\"true\"], unless: [\"true\"], watch: [tls] }",
        );
        HostStateManifest::parse(&command).expect("a command may watch");
    }

    #[test]
    fn a_pods_waits_are_whole_seconds_within_their_limits() {
        let with = |keys: &str| {
            HostStateManifest::parse(
                &WITH_CERTIFICATE.replace("      watch: [tls]\n", &format!("      {keys}\n")),
            )
            .map_err(|p| p.join("\n"))
        };
        for good in [
            "healthy_within: 300",
            "wait_for: { containers: aegis-step- }",
            "wait_for: { containers: aegis-step-, seconds: 180 }",
        ] {
            with(good).expect(good);
        }
        for (bad, says) in [
            (
                "healthy_within: 301",
                "healthy_within must be 1 to 300 seconds",
            ),
            (
                "healthy_within: \"60\"",
                "healthy_within must be 1 to 300 seconds",
            ),
            (
                "wait_for: { seconds: 5 }",
                "wait_for must be a map with containers",
            ),
            (
                "wait_for: { containers: a, seconds: 0 }",
                "seconds from 1 to 240",
            ),
        ] {
            let all = with(bad).unwrap_err();
            assert!(all.contains(says), "{bad}: {all}");
        }
    }

    #[test]
    fn a_certificates_container_uid_is_a_uid_and_needs_its_owner() {
        let with = WITH_CERTIFICATE.replace(
            "      owner: aegis\n    - id: pod",
            "      owner: aegis\n      container_uid: 10000\n    - id: pod",
        );
        HostStateManifest::parse(&with).expect("a container uid with its owner is valid");
        let no_owner = with.replace(
            "      owner: aegis\n      container_uid",
            "      container_uid",
        );
        let all = HostStateManifest::parse(&no_owner).unwrap_err().join("\n");
        assert!(all.contains("container_uid needs owner"), "{all}");
        let bad = with.replace("container_uid: 10000", "container_uid: \"x\"");
        let all = HostStateManifest::parse(&bad).unwrap_err().join("\n");
        assert!(all.contains("container_uid must be a uid"), "{all}");
    }
}
