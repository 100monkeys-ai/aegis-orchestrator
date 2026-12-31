// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The fields each kind of host state resource takes (ADR-157 E6): one table,
//! from which come both the check of a manifest and the schema that agents and
//! editors read. A field that is not in it is refused, because the host would
//! pass over it in silence: `onwer: root`, or a user with `state: absent`,
//! which would be created.
//!
//! What is refused is named by its place, what belongs there and the nearest
//! known name. What the manifest holds there is never repeated: it can be a
//! secret.

use serde_json::{json, Map, Value};

/// What a field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holds {
    Text,
    /// A whole number, not in quotes: the host passes over any other.
    Whole,
    YesNo,
    /// A list of texts.
    Texts,
    /// A list of words, or a line for the shell.
    Command,
    /// Text, a number, or true or false.
    Scalar,
    /// Permissions in octal, as text.
    Mode,
    /// `present` or `absent`.
    Presence,
    /// A user's number.
    Uid,
    /// One IPv4 address.
    Address,
    /// How long a pod may take to be healthy, in seconds.
    HealthyWithin,
    /// The containers a pod's replacement waits for.
    WaitFor,
}
use Holds::*;

struct Field {
    name: &'static str,
    holds: Holds,
    needed: bool,
    about: &'static str,
}

const fn needs(name: &'static str, holds: Holds, about: &'static str) -> Field {
    Field {
        name,
        holds,
        needed: true,
        about,
    }
}

const fn may(name: &'static str, holds: Holds, about: &'static str) -> Field {
    Field {
        name,
        holds,
        needed: false,
        about,
    }
}

struct Kind {
    name: &'static str,
    about: &'static str,
    fields: &'static [Field],
}

const KINDS: &[Kind] = &[
    Kind {
        name: "file",
        about: "A file with this content, or none.",
        fields: &[
            needs("path", Text, "Where the file is."),
            may(
                "content",
                Text,
                "The whole content. Needed unless `state` is `absent`.",
            ),
            may("state", Presence, "`present`, the default, or `absent`."),
            may("owner", Text, "The user that owns it."),
            may("group", Text, "The group that owns it."),
            may("mode", Mode, "Its permissions in octal, in quotes: \"0644\"."),
        ],
    },
    Kind {
        name: "directory",
        about: "A directory that exists. It cannot be removed by a state.",
        fields: &[
            needs("path", Text, "Where the directory is."),
            may("owner", Text, "The user that owns it."),
            may("group", Text, "The group that owns it."),
            may("mode", Mode, "Its permissions in octal, in quotes: \"0755\"."),
        ],
    },
    Kind {
        name: "package",
        about: "A package of the host's package manager.",
        fields: &[
            needs("name", Text, "The package."),
            may("state", Presence, "`present`, the default, or `absent`."),
        ],
    },
    Kind {
        name: "service",
        about: "A systemd service.",
        fields: &[
            needs("name", Text, "The unit."),
            may("enabled", YesNo, "Whether it starts with the host."),
            may("running", YesNo, "Whether it runs now."),
            may(
                "watch",
                Texts,
                "Earlier resources, by id; it is restarted when one of them changed.",
            ),
        ],
    },
    Kind {
        name: "user",
        about: "A user that exists. It cannot be removed by a state.",
        fields: &[
            needs("name", Text, "The user."),
            may("uid", Whole, "The number it is created with."),
            may("groups", Texts, "Groups it is in, beside those it has."),
            may("shell", Text, "The shell it is created with."),
            may(
                "linger",
                YesNo,
                "Whether its services run while it is not signed in.",
            ),
        ],
    },
    Kind {
        name: "group",
        about: "A group that exists. It cannot be removed by a state.",
        fields: &[
            needs("name", Text, "The group."),
            may("gid", Whole, "The number it is created with."),
        ],
    },
    Kind {
        name: "sysctl",
        about: "A kernel setting, now and after a restart.",
        fields: &[
            needs("key", Text, "The setting, such as `vm.swappiness`."),
            needs("value", Scalar, "Its value."),
        ],
    },
    Kind {
        name: "firewall",
        about: "A ufw rule.",
        fields: &[
            needs(
                "rule",
                Text,
                "The rule as ufw takes it, such as `allow 443/tcp`.",
            ),
            may("state", Presence, "`present`, the default, or `absent`."),
        ],
    },
    Kind {
        name: "command",
        about: "A command that runs only when a guard says that it is needed, or one that only reads.",
        fields: &[
            needs("run", Command, "A list of words, or a line for the shell."),
            may("creates", Text, "It does not run when this path exists."),
            may(
                "unless",
                Command,
                "It does not run when this command succeeds.",
            ),
            may(
                "onlyif",
                Command,
                "It runs only when this command succeeds.",
            ),
            may(
                "read",
                YesNo,
                "Whether it only reads. It then runs at every apply, takes no guard, and its answer is in the report.",
            ),
            may(
                "watch",
                Texts,
                "Earlier resources, by id; it runs when one of them changed.",
            ),
        ],
    },
    Kind {
        name: "pod",
        about: "A Podman pod, played from a Kubernetes manifest.",
        fields: &[
            needs("name", Text, "The pod."),
            needs("spec", Text, "The Kubernetes manifest, as text."),
            needs("user", Text, "The user whose Podman runs it."),
            may("network", Text, "The Podman network it joins."),
            may(
                "ip",
                Address,
                "Its fixed address in `network`, for a pod that something else names by address.",
            ),
            may(
                "watch",
                Texts,
                "Earlier resources, by id; it is replaced when one of them changed.",
            ),
            may(
                "healthy_within",
                HealthyWithin,
                "The seconds it may take to be healthy after it was played, 1 to 300.",
            ),
            may(
                "wait_for",
                WaitFor,
                "Containers beside it that may end before it is replaced.",
            ),
        ],
    },
    Kind {
        name: "certificate",
        about: "A certificate and its key, issued by OpenBao and renewed in time.",
        fields: &[
            needs("pki", Text, "The issuing path, `<mount>/issue/<role>`."),
            needs("openbao", Text, "The address of OpenBao."),
            needs("role_id", Text, "One `((secret.NAME))`."),
            needs("secret_id", Text, "One `((secret.NAME))`."),
            needs("common_name", Text, "The name it is issued for."),
            may("alt_names", Texts, "Other names."),
            may("ip_sans", Texts, "Addresses."),
            needs("cert_path", Text, "Where the certificate is written."),
            needs("key_path", Text, "Where its key is written."),
            may(
                "ca_path",
                Text,
                "Where the issuer's certificate is written.",
            ),
            may("owner", Text, "The user that owns the files."),
            may("group", Text, "The group that owns the files."),
            may(
                "container_uid",
                Uid,
                "A user inside the owner's rootless containers, which owns the files instead.",
            ),
            may(
                "renew_before_hours",
                Whole,
                "How long before its end it is renewed.",
            ),
        ],
    },
];

impl Holds {
    fn in_words(self) -> &'static str {
        match self {
            Text => "text",
            Whole => "a whole number, not in quotes",
            YesNo => "true or false, not in quotes",
            Texts => "a list of texts",
            Command => "text, or a list of texts",
            Scalar => "text, a number, or true or false",
            Mode => "an octal number in quotes, such as \"0644\"",
            Presence => "present or absent",
            Uid => "a uid, a whole number, not in quotes",
            Address => "one IPv4 address, beside a network",
            HealthyWithin => "1 to 300 seconds, a whole number, not in quotes",
            WaitFor => {
                "a map with containers, the start of their names, and, if wanted, seconds from 1 to 240"
            }
        }
    }

    fn fits(self, v: &Value) -> bool {
        let texts = |v: &Value| {
            v.as_array()
                .is_some_and(|list| list.iter().all(Value::is_string))
        };
        match self {
            Text => v.is_string(),
            Whole => v.as_u64().is_some(),
            YesNo => v.is_boolean(),
            Texts => texts(v),
            Command => v.is_string() || texts(v),
            Scalar => v.is_string() || v.is_number() || v.is_boolean(),
            Mode => v.as_str().is_some_and(mode_ok),
            Presence => v
                .as_str()
                .is_some_and(|s| matches!(s, "present" | "absent") || s.contains("((")),
            Uid => v.as_u64().is_some_and(|n| n <= u64::from(u32::MAX)),
            Address => v
                .as_str()
                .is_some_and(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok()),
            HealthyWithin => within(v, HEALTHY_WITHIN_MAX),
            WaitFor => v.as_object().is_some_and(|wait| {
                wait.get("containers")
                    .and_then(Value::as_str)
                    .is_some_and(|start| !start.is_empty())
                    && wait.iter().all(|(name, v)| match name.as_str() {
                        "containers" => true,
                        "seconds" => within(v, WAIT_FOR_MAX),
                        _ => false,
                    })
            }),
        }
    }

    fn schema(self) -> Value {
        let text = json!({ "type": "string" });
        let texts = json!({ "type": "array", "items": text });
        match self {
            Text => text,
            Whole => json!({ "type": "integer", "minimum": 0 }),
            YesNo => json!({ "type": "boolean" }),
            Texts => texts,
            Command => json!({ "anyOf": [text, texts] }),
            Scalar => json!({ "type": ["string", "number", "boolean"] }),
            Mode => json!({ "type": "string", "pattern": MODE }),
            Presence => json!({ "type": "string", "pattern": PRESENCE }),
            Uid => json!({ "type": "integer", "minimum": 0, "maximum": u32::MAX }),
            Address => json!({ "type": "string", "pattern": ADDRESS }),
            HealthyWithin => {
                json!({ "type": "integer", "minimum": 1, "maximum": HEALTHY_WITHIN_MAX })
            }
            WaitFor => json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["containers"],
                "properties": {
                    "containers": {
                        "type": "string",
                        "minLength": 1,
                        "description": "The start of their names.",
                    },
                    "seconds": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": WAIT_FOR_MAX,
                        "description": "The longest wait.",
                    },
                },
            }),
        }
    }
}

/// The most seconds a pod's `healthy_within` and its `wait_for` may name. The
/// edge holds them to the same.
const HEALTHY_WITHIN_MAX: u64 = 300;
const WAIT_FOR_MAX: u64 = 240;

/// Whether `v` is a whole number from 1 to `most`.
fn within(v: &Value, most: u64) -> bool {
    v.as_u64().is_some_and(|n| (1..=most).contains(&n))
}

/// Four numbers from 0 to 255 without zeros before them.
const ADDRESS: &str = r"^((25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])\.){3}(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])$";

/// [`mode_ok`] as a pattern.
const MODE: &str = r"^(0o)?[0-7]{1,5}$|\(\(";

/// `present` or `absent`, or text that a placeholder still fills in.
const PRESENCE: &str = r"^(present|absent)$|\(\(";

/// An octal number, or text that a placeholder still fills in.
fn mode_ok(mode: &str) -> bool {
    let digits = mode.strip_prefix("0o").unwrap_or(mode);
    mode.contains("((")
        || ((1..=5).contains(&digits.len()) && digits.bytes().all(|b| (b'0'..=b'7').contains(&b)))
}

/// Every problem with the fields of `resource`, which stands `at` and is of
/// `kind`: a field the kind does not take, and one that does not hold what
/// belongs there. Missing fields, and what a
/// `watch` may name, are the manifest's own checks.
pub(super) fn problems(at: &str, kind: &str, resource: &Value) -> Vec<String> {
    let Some(kind) = KINDS.iter().find(|k| k.name == kind) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (name, value) in resource.as_object().into_iter().flatten() {
        if matches!(name.as_str(), "id" | "kind") {
            continue;
        }
        let place = format!("{at} ({})", kind.name);
        match kind.fields.iter().find(|f| f.name == name) {
            Some(field) if field.holds.fits(value) => {}
            Some(field) => found.push(format!(
                "{place}: {} must be {}",
                field.name,
                field.holds.in_words()
            )),
            // The manifest's own checks say which kinds may watch, and where
            // a text may be named by its file.
            None if matches!(name.as_str(), "watch" | "content_from") => {}
            None => {
                let takes: Vec<&str> = kind.fields.iter().map(|f| f.name).collect();
                let meant = nearest(name, &takes)
                    .map(|known| format!(" (did you mean {known}?)"))
                    .unwrap_or_default();
                found.push(format!(
                    "{place} has a field it does not take{meant}; it takes id, kind, {}",
                    takes.join(", ")
                ));
            }
        }
    }
    found
}

/// The known name that `name` most likely stands for, when one is close.
fn nearest<'a>(name: &str, known: &[&'a str]) -> Option<&'a str> {
    // No known name is longer, and a manifest can hold any text here.
    if name.len() > 32 {
        return None;
    }
    known
        .iter()
        .map(|k| (steps(name, k), *k))
        .filter(|(steps, k)| *steps <= 2 && *steps < k.len())
        .min_by_key(|(steps, _)| *steps)
        .map(|(_, k)| k)
}

/// How many letters must be added, removed or changed to turn `a` into `b`.
fn steps(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut before = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let change = before + usize::from(x != *y);
            before = row[j + 1];
            row[j + 1] = change.min(before + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// Whether some kind takes a field of this name.
pub fn is_a_field(name: &str) -> bool {
    matches!(name, "id" | "kind")
        || KINDS
            .iter()
            .any(|k| k.fields.iter().any(|f| f.name == name))
}

/// The JSON Schema of a host state's manifest.
pub fn schema() -> Value {
    let texts = json!({ "type": "object", "additionalProperties": { "type": "string" } });
    let resources: Vec<Value> = KINDS.iter().map(resource_schema).collect();
    json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "HostState",
        "description": "What a set of hosts should look like: resources, applied in order.",
        "type": "object",
        "additionalProperties": false,
        "required": ["apiVersion", "kind", "metadata", "spec"],
        "properties": {
            "apiVersion": { "const": "100monkeys.ai/v1" },
            "kind": { "const": "HostState" },
            "metadata": {
                "type": "object",
                "additionalProperties": false,
                "required": ["name"],
                "properties": {
                    "name": { "type": "string", "pattern": "^[a-z0-9][a-z0-9.-]{0,62}$" },
                    "description": { "type": ["string", "null"] },
                    "labels": texts,
                },
            },
            "spec": {
                "type": "object",
                "additionalProperties": false,
                "required": ["target", "resources"],
                "properties": {
                    "target": target_schema(),
                    "security_context": {
                        "type": ["string", "null"],
                        "description": "The security context the hosts apply it under.",
                    },
                    "continue_on_failure": {
                        "type": "boolean",
                        "description": "Go on after a resource that failed.",
                    },
                    "vars": {
                        "type": "object",
                        "description": "Plain values, named in a resource as ((vars.NAME)).",
                        "additionalProperties": { "type": "string" },
                    },
                    "secrets": {
                        "type": "object",
                        "description": "Where each secret is, as path#field. A resource names \
                                        one as ((secret.NAME)). Never a value.",
                        "additionalProperties": { "type": "string", "pattern": "^[^#]+#[^#]+$" },
                    },
                    "resources": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "oneOf": resources },
                    },
                },
            },
        },
    })
}

fn target_schema() -> Value {
    let one = |name: &str, holds: Value| {
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [name],
            "properties": { name: holds },
        })
    };
    json!({
        "description": "The hosts it applies to: one, a group, those with certain tags, or all.",
        "oneOf": [
            { "const": "All" },
            one("Node", json!({ "type": "string" })),
            one("Group", json!({ "type": "string" })),
            one("Selector", json!({ "type": "object" })),
        ],
    })
}

fn resource_schema(kind: &Kind) -> Value {
    let mut properties = Map::new();
    properties.insert(
        "id".into(),
        json!({ "type": "string", "minLength": 1, "description": "Its name in this state." }),
    );
    properties.insert("kind".into(), json!({ "const": kind.name }));
    let mut required = vec!["id", "kind"];
    for field in kind.fields {
        let mut holds = field.holds.schema();
        holds["description"] = json!(field.about);
        properties.insert(field.name.into(), holds);
        if field.needed {
            required.push(field.name);
        }
    }
    let mut schema = json!({
        "title": kind.name,
        "description": kind.about,
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": properties,
    });
    match kind.name {
        "file" => {
            schema["anyOf"] = json!([
                { "required": ["content"] },
                { "required": ["state"], "properties": { "state": { "const": "absent" } } },
            ]);
        }
        "command" => {
            let guards = ["creates", "unless", "onlyif"];
            let guard: Vec<Value> = guards.iter().map(|g| json!({ "required": [g] })).collect();
            schema["oneOf"] = json!([
                { "anyOf": guard, "properties": { "read": { "const": false } } },
                {
                    "required": ["read"],
                    "properties": { "read": { "const": true } },
                    "not": { "anyOf": guard },
                },
            ]);
        }
        "pod" => {
            schema["dependencies"] = json!({ "ip": ["network"] });
        }
        "certificate" => {
            schema["dependencies"] = json!({ "container_uid": ["owner"] });
        }
        _ => {}
    }
    schema
}

#[cfg(test)]
mod tests;
