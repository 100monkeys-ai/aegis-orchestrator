// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The model APIs whose keys the network layer injects (AEGIS ADR-172 D3).
//!
//! Each is one fixed host and the header its key goes in. Who runs the node,
//! or the tenant, supplies only where the key is kept: the rule made from it
//! ends the host's TLS at the network layer, which adds the key to each
//! request, so the container that calls the API never holds it.

use super::network_policy::{EgressRule, EgressRuleSpec, Protocol, SecretInjection, TlsMode};

/// A model provider's API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelApi {
    pub name: &'static str,
    pub host: &'static str,
    /// The header its key goes in.
    pub header: &'static str,
    /// What the header's value puts before the key.
    prefix: &'static str,
}

/// The built-in model APIs.
pub const MODEL_APIS: &[ModelApi] = &[
    ModelApi {
        name: "anthropic",
        host: "api.anthropic.com",
        header: "x-api-key",
        prefix: "",
    },
    ModelApi {
        name: "openai",
        host: "api.openai.com",
        header: "authorization",
        prefix: "Bearer ",
    },
    ModelApi {
        name: "xai",
        host: "api.x.ai",
        header: "authorization",
        prefix: "Bearer ",
    },
];

/// The model API called `name`.
pub fn model_api(name: &str) -> Option<&'static ModelApi> {
    MODEL_APIS.iter().find(|api| api.name == name)
}

impl ModelApi {
    /// The egress rule that reaches this API with the key kept at `secret`,
    /// a `PATH#FIELD` of the workspace's secrets. With none, or with one that
    /// is not a path, the refusal names the host: a key is never passed to
    /// the container instead.
    pub fn rule(&self, secret: Option<&str>) -> Result<EgressRule, String> {
        let Some(secret) = secret else {
            return Err(format!(
                "{} needs an API key: name the secret that holds it, as PATH#FIELD; it is added at the network layer and never given to the container",
                self.host
            ));
        };
        EgressRule::try_from(EgressRuleSpec {
            host: Some(self.host.to_string()),
            ports: vec![443],
            protocol: Some(Protocol::Http),
            tls: Some(TlsMode::Terminate),
            inject: Some(SecretInjection {
                header: self.header.to_string(),
                secret: format!("{}((secret.{secret}))", self.prefix),
            }),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_apis_rule_injects_its_key_at_its_one_host() {
        for (name, host, header, secret) in [
            (
                "anthropic",
                "api.anthropic.com",
                "x-api-key",
                "((secret.models/key#value))",
            ),
            (
                "openai",
                "api.openai.com",
                "authorization",
                "Bearer ((secret.models/key#value))",
            ),
            (
                "xai",
                "api.x.ai",
                "authorization",
                "Bearer ((secret.models/key#value))",
            ),
        ] {
            let rule = model_api(name)
                .unwrap()
                .rule(Some("models/key#value"))
                .unwrap();
            assert_eq!(rule.tls, TlsMode::Terminate, "{name}");
            assert_eq!(rule.ports, vec![443], "{name}");
            assert!(rule.to_string().starts_with(host), "{rule}");
            assert_eq!(
                rule.inject,
                Some(SecretInjection {
                    header: header.to_string(),
                    secret: secret.to_string(),
                }),
                "{name}"
            );
        }
        assert_eq!(model_api("other"), None);
    }

    #[test]
    fn a_model_api_whose_key_cannot_be_injected_is_refused_naming_its_host() {
        let api = model_api("anthropic").unwrap();
        for secret in [None, Some("sk-ant-literal"), Some("../other#key")] {
            let refused = api.rule(secret).unwrap_err();
            assert!(refused.contains("api.anthropic.com"), "{refused}");
            assert!(!refused.contains("sk-ant-literal"), "{refused}");
        }
    }
}
