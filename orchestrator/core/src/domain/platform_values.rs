// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Platform values in state templates (AEGIS ADR-157 D3, ADR-171)
//!
//! A host state or provider state names a value of the platform as
//! `((platform.NAME))`, resolved when the state is planned or applied, as a
//! secret is. Every value states who may name it ([`Reach`]).
//! `trust_bundle` is public: the platform CA's root, which a Kubernetes
//! deployment gives the temporal worker so it can check the orchestrator
//! before it sends its service-account token. `alert_receiver` is the
//! address alerts go to, for one workspace's notification policies.
//! Nothing is written by hand: the deployment declares the file or the
//! ConfigMap with `((platform.trust_bundle))`, and a pipeline applies it.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::domain::shared_kernel::TenantId;

/// Who may name a platform value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Every workspace, anywhere in a state: the value is public.
    Everyone,
    /// The workspace it was set for, and only as the receiver of a
    /// `notification_policy`.
    OneWorkspace,
}

/// A value a state may name.
pub struct PlatformValueKind {
    pub name: &'static str,
    pub reach: Reach,
    /// What the orchestrator has instead when it cannot give the value.
    missing: &'static str,
}

/// The values a state may name.
pub const PLATFORM_VALUES: &[PlatformValueKind] = &[
    PlatformValueKind {
        name: "trust_bundle",
        reach: Reach::Everyone,
        missing: "no platform CA: spec.platform is not configured",
    },
    PlatformValueKind {
        name: "alert_receiver",
        reach: Reach::OneWorkspace,
        missing: "no alert receiver for this workspace: see spec.platform.alert_receiver",
    },
];

fn kind_of(name: &str) -> Option<&'static PlatformValueKind> {
    PLATFORM_VALUES.iter().find(|kind| kind.name == name)
}

#[derive(Clone, PartialEq, Eq)]
struct Held {
    value: String,
    /// The workspace a [`Reach::OneWorkspace`] value was set for.
    owner: Option<TenantId>,
}

/// The platform values this orchestrator has: none of them without
/// `spec.platform`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct PlatformValues(BTreeMap<String, Held>);

/// The names alone: a value may be one workspace's.
impl std::fmt::Debug for PlatformValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// `text` with each `value` in it, in whatever letters of ASCII, replaced by
/// `by`.
fn replace_any_case(text: &str, value: &str, by: &str) -> String {
    if value.is_empty() {
        return text.to_string();
    }
    // The same length and boundaries as `text`: only ASCII letters change.
    let lower = text.to_ascii_lowercase();
    let value = value.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (at, found) in lower.match_indices(value.as_str()) {
        out.push_str(&text[last..at]);
        out.push_str(by);
        last = at + found.len();
    }
    out.push_str(&text[last..]);
    out
}

impl PlatformValues {
    pub fn with_trust_bundle(trust_bundle_pem: String) -> Self {
        Self(BTreeMap::from([(
            "trust_bundle".to_string(),
            Held {
                value: trust_bundle_pem,
                owner: None,
            },
        )]))
    }

    /// The address alerts go to, for the states of `workspace` alone.
    pub fn with_alert_receiver(mut self, workspace: TenantId, address: String) -> Self {
        self.0.insert(
            "alert_receiver".to_string(),
            Held {
                value: address,
                owner: Some(workspace),
            },
        );
        self
    }

    /// The values a state of `workspace` may name.
    pub fn for_workspace(&self, workspace: &TenantId) -> Self {
        let given = self
            .0
            .iter()
            .filter(|(_, held)| held.owner.as_ref().is_none_or(|owner| owner == workspace))
            .map(|(name, held)| {
                let value = held.value.clone();
                (name.clone(), Held { value, owner: None })
            });
        Self(given.collect())
    }

    /// The value of `name`. One that belongs to a workspace is not given
    /// until [`Self::for_workspace`] named it.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .get(name)
            .filter(|held| held.owner.is_none())
            .map(|held| held.value.as_str())
    }

    /// `text` with each value that belongs to `workspace` replaced by its
    /// placeholder, for what a provider answered about a call.
    pub fn hide(&self, workspace: &TenantId, text: String) -> String {
        self.0
            .iter()
            .filter(|(_, held)| held.owner.as_ref() == Some(workspace))
            .fold(text, |text, (name, held)| {
                replace_any_case(&text, &held.value, &format!("((platform.{name}))"))
            })
    }

    /// Why `used` cannot be resolved here, if it cannot: the names this
    /// orchestrator has no value for.
    pub fn unavailable(&self, used: &[String]) -> Option<String> {
        let missing: Vec<&str> = used
            .iter()
            .map(String::as_str)
            .filter(|name| self.get(name).is_none())
            .collect();
        (!missing.is_empty()).then(|| {
            format!(
                "this state names (({})), and this orchestrator has {}",
                missing
                    .iter()
                    .map(|name| format!("platform.{name}"))
                    .collect::<Vec<_>>()
                    .join(")), (("),
                missing
                    .iter()
                    .map(|name| kind_of(name).map_or("no such value", |kind| kind.missing))
                    .collect::<Vec<_>>()
                    .join(" and ")
            )
        })
    }
}

/// Every `((platform.NAME))` in `s`: its range and name.
fn placeholders(s: &str) -> Vec<(std::ops::Range<usize>, &str)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(open) = s[from..].find("((").map(|i| i + from) {
        let Some(close) = s[open + 2..].find("))").map(|i| i + open + 2) else {
            break;
        };
        if let Some(name) = s[open + 2..close].trim().strip_prefix("platform.") {
            out.push((open..close + 2, name));
        }
        from = close + 2;
    }
    out
}

fn each_string<'a>(v: &'a Value, f: &mut dyn FnMut(&'a str)) {
    match v {
        Value::String(s) => f(s),
        Value::Array(items) => items.iter().for_each(|item| each_string(item, f)),
        Value::Object(map) => map.values().for_each(|item| each_string(item, f)),
        _ => {}
    }
}

/// The platform values `resources` name, each once, in order.
pub fn used(resources: &[Value]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for resource in resources {
        each_string(resource, &mut |s| {
            for (_, name) in placeholders(s) {
                if !names.iter().any(|n| n == name) {
                    names.push(name.to_string());
                }
            }
        });
    }
    names
}

/// The names among `resources` whose value belongs to one workspace.
pub fn of_one_workspace(resources: &[Value]) -> Vec<String> {
    let mut names = used(resources);
    names.retain(|name| kind_of(name).is_some_and(|kind| kind.reach == Reach::OneWorkspace));
    names
}

/// `resource` without the receivers of a `notification_policy` that are
/// one placeholder and nothing else.
fn without_receivers(resource: &Value) -> Value {
    let mut rest = resource.clone();
    if rest.get("kind").and_then(Value::as_str) != Some("notification_policy") {
        return rest;
    }
    let receivers = rest
        .pointer_mut("/mechanisms/email")
        .and_then(Value::as_array_mut);
    for receiver in receivers.into_iter().flatten() {
        let whole = receiver
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| placeholders(id).iter().any(|(at, _)| *at == (0..id.len())));
        if whole {
            receiver["id"] = Value::Null;
        }
    }
    rest
}

/// A problem for each resource with a `((platform.NAME))` that names no
/// platform value, and for each value of one workspace that is not a receiver.
pub fn problems(resources: &[Value]) -> Vec<String> {
    let names_an_unknown = |resource: &Value| {
        let used = used(std::slice::from_ref(resource));
        used.iter().any(|name| kind_of(name).is_none())
    };
    let unknown = resources
        .iter()
        .enumerate()
        .filter(|(_, resource)| names_an_unknown(resource))
        .map(|(i, _)| {
            let known: Vec<&str> = PLATFORM_VALUES.iter().map(|kind| kind.name).collect();
            format!(
                "spec.resources[{i}] uses a ((platform.NAME)) that is no platform value; the platform values are {}",
                known.join(", ")
            )
        });
    let elsewhere: Vec<Value> = resources.iter().map(without_receivers).collect();
    let misplaced = of_one_workspace(&elsewhere).into_iter().map(|name| {
        format!(
            "((platform.{name})) is only the receiver of a notification_policy: \
             the whole id of one of its mechanisms.email"
        )
    });
    unknown.chain(misplaced).collect()
}

/// `v` with every `((platform.NAME))` the values hold replaced.
pub fn render(v: &Value, values: &PlatformValues) -> Value {
    match v {
        Value::String(s) => {
            let mut out = String::with_capacity(s.len());
            let mut last = 0;
            for (range, name) in placeholders(s) {
                out.push_str(&s[last..range.start]);
                out.push_str(values.get(name).unwrap_or(&s[range.clone()]));
                last = range.end;
            }
            out.push_str(&s[last..]);
            Value::String(out)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| render(item, values)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), render(item, values)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_state_names_the_trust_bundle_and_nothing_else_of_the_platform() {
        let resources = vec![json!({
            "id": "ca", "kind": "file", "path": "/etc/aegis-platform/ca.pem",
            "content": "(( platform.trust_bundle ))",
            "note": "((platform.trust_bundle)) and ((secret.db))"
        })];
        assert_eq!(used(&resources), vec!["trust_bundle"]);
        assert!(problems(&resources).is_empty());

        let values = PlatformValues::with_trust_bundle("-----BEGIN CERTIFICATE-----\n".into());
        let rendered = render(&resources[0], &values);
        assert_eq!(rendered["content"], "-----BEGIN CERTIFICATE-----\n");
        assert_eq!(
            rendered["note"], "-----BEGIN CERTIFICATE-----\n and ((secret.db))",
            "other scopes are left to their own resolver"
        );

        let unknown = vec![json!({ "content": "((platform.ca_key))" })];
        assert_eq!(
            problems(&unknown),
            vec![
                "spec.resources[0] uses a ((platform.NAME)) that is no platform value; the platform values are trust_bundle, alert_receiver"
            ]
        );

        assert_eq!(
            PlatformValues::default()
                .unavailable(&used(&resources))
                .as_deref(),
            Some(
                "this state names ((platform.trust_bundle)), and this orchestrator has no \
                 platform CA: spec.platform is not configured"
            )
        );
        assert_eq!(values.unavailable(&used(&resources)), None);
    }

    fn workspace(n: u8) -> TenantId {
        TenantId::new(format!("t-{n:032x}")).unwrap()
    }

    /// A value of one workspace is there for that workspace alone, and
    /// nowhere until a workspace is named.
    #[test]
    fn a_value_of_one_workspace_is_given_to_it_alone() {
        let values = PlatformValues::with_trust_bundle("ROOT".into())
            .with_alert_receiver(workspace(1), "Ops@example.com".into());
        assert_eq!(values.get("alert_receiver"), None);
        assert_eq!(
            values.for_workspace(&workspace(1)).get("alert_receiver"),
            Some("Ops@example.com")
        );
        let another = values.for_workspace(&workspace(2));
        assert_eq!(another.get("alert_receiver"), None);
        assert_eq!(another.get("trust_bundle"), Some("ROOT"));
        assert!(!format!("{values:?}").contains("example.com"), "{values:?}");

        // A provider may answer the address in other letters than it was sent.
        let said = "sent to Ops@example.com, stored as ops@example.com.".to_string();
        assert_eq!(
            values.hide(&workspace(1), said.clone()),
            "sent to ((platform.alert_receiver)), stored as ((platform.alert_receiver))."
        );
        assert_eq!(values.hide(&workspace(2), said.clone()), said);
    }

    /// Every value says who may name it, and one of a single workspace is
    /// the whole receiver of a notification policy or nothing.
    #[test]
    fn a_value_of_one_workspace_is_only_a_receiver() {
        let reach: Vec<(&str, Reach)> = PLATFORM_VALUES.iter().map(|k| (k.name, k.reach)).collect();
        assert_eq!(
            reach,
            [
                ("trust_bundle", Reach::Everyone),
                ("alert_receiver", Reach::OneWorkspace)
            ]
        );
        let policy = |kind: &str, name: &str, to: &str| {
            vec![json!({ "id": "mail", "kind": kind, "name": name,
                         "mechanisms": { "email": [{ "id": to }] } })]
        };
        let whole = "((platform.alert_receiver))";
        assert_eq!(
            problems(&policy("notification_policy", "down", whole)),
            Vec::<String>::new()
        );
        for resources in [
            policy("notification_policy", whole, whole),
            policy(
                "notification_policy",
                "down",
                "x((platform.alert_receiver))",
            ),
            policy("label", "down", whole),
            vec![json!({ "id": "f", "kind": "file", "path": "/a", "content": whole })],
        ] {
            let p = problems(&resources);
            assert!(
                p.iter().any(|x| x.contains("only the receiver")),
                "{resources:?}: {p:?}"
            );
        }
    }
}
