// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The network policy on the wire (AEGIS ADR-169, Update of 2026-12-19,
//! item 2): the typed `aegis.runtime.v1.NetworkPolicy` a ContainerRun step
//! request carries, read back into the domain's policy through the same
//! validation a manifest's goes through, so a sender can never pass a rule
//! a manifest could not declare.

use crate::domain::network_event::NetworkSummary;
use crate::domain::network_policy::{
    EgressRuleSpec, EgressTarget, HostPattern, NetworkPolicy, NetworkPolicySpec, Protocol,
    SecretInjection, TlsMode,
};
use crate::infrastructure::aegis_runtime_proto as wire;

fn port(value: u32) -> Result<u16, String> {
    u16::try_from(value).map_err(|_| format!("port {value} is not a port"))
}

/// The domain policy a request's `network` names, validated as a
/// manifest's is; absent is no egress at all.
pub fn policy_from_wire(policy: Option<wire::NetworkPolicy>) -> Result<NetworkPolicy, String> {
    let Some(policy) = policy else {
        return Ok(NetworkPolicy::deny_all());
    };
    let mut egress = Vec::new();
    for rule in policy.egress {
        let (host, preset, any_public_host) = match rule.target {
            Some(wire::egress_rule::Target::Host(host)) => (Some(host), None, None),
            Some(wire::egress_rule::Target::Preset(preset)) => (None, Some(preset), None),
            Some(wire::egress_rule::Target::AnyPublicHost(any)) => (None, None, Some(any)),
            None => (None, None, None),
        };
        let protocol = match wire::NetworkProtocol::try_from(rule.protocol) {
            Ok(wire::NetworkProtocol::Unspecified) => None,
            Ok(wire::NetworkProtocol::Tls) => Some(Protocol::Tls),
            Ok(wire::NetworkProtocol::Http) => Some(Protocol::Http),
            Ok(wire::NetworkProtocol::Tcp) => Some(Protocol::Tcp),
            Ok(wire::NetworkProtocol::Ssh) => Some(Protocol::Ssh),
            Err(_) => {
                return Err(format!(
                    "protocol {} is not tls, http, tcp or ssh",
                    rule.protocol
                ))
            }
        };
        let tls = match wire::TlsMode::try_from(rule.tls) {
            Ok(wire::TlsMode::Passthrough) => None,
            Ok(wire::TlsMode::Terminate) => Some(TlsMode::Terminate),
            Err(_) => {
                return Err(format!(
                    "tls mode {} is not passthrough or terminate",
                    rule.tls
                ))
            }
        };
        let spec = EgressRuleSpec {
            host,
            preset,
            any_public_host,
            ports: rule.ports.into_iter().map(port).collect::<Result<_, _>>()?,
            protocol,
            tls,
            paths: rule.paths,
            inject: rule.inject.map(|i| SecretInjection {
                header: i.header,
                secret: i.secret,
            }),
        };
        egress.push(spec.try_into()?);
    }
    let mut peers = Vec::new();
    for peer in policy.peers {
        peers.push(crate::domain::network_policy::PeerRule {
            service: peer.service,
            ports: peer.ports.into_iter().map(port).collect::<Result<_, _>>()?,
        });
    }
    NetworkPolicySpec { egress, peers }.try_into()
}

/// The wire form of a domain policy, as a sender writes it.
pub fn policy_to_wire(policy: &NetworkPolicy) -> wire::NetworkPolicy {
    wire::NetworkPolicy {
        egress: policy
            .egress
            .iter()
            .map(|rule| wire::EgressRule {
                target: Some(match &rule.target {
                    EgressTarget::Host(pattern) => wire::egress_rule::Target::Host(match pattern {
                        HostPattern::Exact(name) => name.clone(),
                        HostPattern::Wildcard(suffix) => format!("*.{suffix}"),
                        HostPattern::Address(address) => address.to_string(),
                    }),
                    EgressTarget::Preset(name) => wire::egress_rule::Target::Preset(name.clone()),
                    EgressTarget::AnyPublicHost => wire::egress_rule::Target::AnyPublicHost(true),
                }),
                ports: rule.ports.iter().map(|p| u32::from(*p)).collect(),
                protocol: match rule.protocol {
                    None => wire::NetworkProtocol::Unspecified,
                    Some(Protocol::Tls) => wire::NetworkProtocol::Tls,
                    Some(Protocol::Http) => wire::NetworkProtocol::Http,
                    Some(Protocol::Tcp) => wire::NetworkProtocol::Tcp,
                    Some(Protocol::Ssh) => wire::NetworkProtocol::Ssh,
                } as i32,
                tls: match rule.tls {
                    TlsMode::Passthrough => wire::TlsMode::Passthrough,
                    TlsMode::Terminate => wire::TlsMode::Terminate,
                } as i32,
                paths: rule.paths.iter().map(|p| p.to_string()).collect(),
                inject: rule.inject.as_ref().map(|i| wire::SecretInjection {
                    header: i.header.clone(),
                    secret: i.secret.clone(),
                }),
            })
            .collect(),
        peers: policy
            .peers
            .iter()
            .map(|p| wire::PeerRule {
                service: p.service.clone(),
                ports: p.ports.iter().map(|p| u32::from(*p)).collect(),
            })
            .collect(),
    }
}

/// What the network layer carried and refused for a step's container, as the
/// step's response carries it (AEGIS ADR-169 D11). It is the summary the
/// step's output shows: no refused name in it holds one of the step's secrets.
pub fn summary_to_wire(summary: NetworkSummary) -> wire::StepNetworkSummary {
    wire::StepNetworkSummary {
        allowed: summary.allowed,
        denied: summary.denied,
        denied_further: summary.denied_further,
    }
}

/// The wire form of a domain policy as JSON, in the request's own field
/// names with enums by name: what the Temporal worker sends on a step's
/// request as it reads it, field for field (AEGIS ADR-169 D10, Batch 2).
pub fn policy_wire_json(policy: &NetworkPolicy) -> serde_json::Value {
    use serde_json::{json, Map, Value};
    let wire = policy_to_wire(policy);
    let egress: Vec<Value> = wire
        .egress
        .iter()
        .map(|rule| {
            let mut out = Map::new();
            match &rule.target {
                Some(wire::egress_rule::Target::Host(host)) => {
                    out.insert("host".into(), json!(host));
                }
                Some(wire::egress_rule::Target::Preset(preset)) => {
                    out.insert("preset".into(), json!(preset));
                }
                Some(wire::egress_rule::Target::AnyPublicHost(any)) => {
                    out.insert("any_public_host".into(), json!(any));
                }
                None => {}
            }
            out.insert("ports".into(), json!(rule.ports));
            out.insert(
                "protocol".into(),
                json!(wire::NetworkProtocol::try_from(rule.protocol)
                    .unwrap_or(wire::NetworkProtocol::Unspecified)
                    .as_str_name()),
            );
            out.insert(
                "tls".into(),
                json!(wire::TlsMode::try_from(rule.tls)
                    .unwrap_or(wire::TlsMode::Passthrough)
                    .as_str_name()),
            );
            out.insert("paths".into(), json!(rule.paths));
            if let Some(inject) = &rule.inject {
                out.insert(
                    "inject".into(),
                    json!({"header": inject.header, "secret": inject.secret}),
                );
            }
            Value::Object(out)
        })
        .collect();
    let peers: Vec<Value> = wire
        .peers
        .iter()
        .map(|peer| json!({"service": peer.service, "ports": peer.ports}))
        .collect();
    json!({ "egress": egress, "peers": peers })
}

#[cfg(test)]
mod tests {
    use super::summary_to_wire;
    use crate::domain::network_event::NetworkSummary;

    /// AEGIS ADR-169 D11: a step's response says what the network layer
    /// carried and refused for its container, field for field.
    #[test]
    fn a_steps_network_summary_goes_on_the_wire_field_for_field() {
        let summary = NetworkSummary {
            allowed: 3,
            denied: vec!["example.com:443".to_string(), "example.org".to_string()],
            denied_further: 2,
        };
        let sent = summary_to_wire(summary);
        assert_eq!(sent.allowed, 3);
        assert_eq!(sent.denied, ["example.com:443", "example.org"]);
        assert_eq!(sent.denied_further, 2);
    }
}
