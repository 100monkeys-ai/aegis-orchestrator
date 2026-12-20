// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Public platform values in state templates (AEGIS ADR-157 D3, ADR-171)
//!
//! A host state or provider state names a value of the platform as
//! `((platform.NAME))`, resolved when the state is planned or applied, as a
//! secret is. Every value here is public: `trust_bundle` is the platform
//! CA's root, which a Kubernetes deployment gives the temporal worker so it
//! can check the orchestrator before it sends its service-account token.
//! Nothing is written by hand: the deployment declares the file or the
//! ConfigMap with `((platform.trust_bundle))`, and a pipeline applies it.

use std::collections::BTreeMap;

use serde_json::Value;

/// The values a state may name.
pub const PLATFORM_VALUES: &[&str] = &["trust_bundle"];

/// The platform values this orchestrator has: none of them without
/// `spec.platform`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlatformValues(BTreeMap<String, String>);

impl PlatformValues {
    pub fn with_trust_bundle(trust_bundle_pem: String) -> Self {
        Self(BTreeMap::from([(
            "trust_bundle".to_string(),
            trust_bundle_pem,
        )]))
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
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
                "this state names (({})), and this orchestrator has no platform CA: \
                 spec.platform is not configured",
                missing
                    .iter()
                    .map(|name| format!("platform.{name}"))
                    .collect::<Vec<_>>()
                    .join(")), ((")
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

/// A problem for each `((platform.NAME))` that names no platform value.
pub fn problems(resources: &[Value]) -> Vec<String> {
    used(resources)
        .into_iter()
        .filter(|name| !PLATFORM_VALUES.contains(&name.as_str()))
        .map(|name| {
            format!(
                "((platform.{name})) names no platform value: the platform values are {}",
                PLATFORM_VALUES.join(", ")
            )
        })
        .collect()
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
                "((platform.ca_key)) names no platform value: the platform values are trust_bundle"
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
}
