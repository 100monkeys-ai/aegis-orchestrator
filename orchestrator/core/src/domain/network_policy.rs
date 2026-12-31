// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The network policy (AEGIS ADR-169 D1, D4, D5)
//!
//! What a workload may reach through the network layer: a list of egress
//! rules and a list of peer rules. One type serves an agent's
//! `spec.security.network`, a ContainerRun or ParallelContainerRun state's
//! `network` and a workflow's `spec.network`.
//!
//! A policy only admits. No policy, or `egress: []`, admits nothing. A
//! policy is validated when it is read: every refusal of D1 is its own
//! sentence, so a manifest that cannot be honoured is refused at
//! registration and never at run time.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::net::IpAddr;

use crate::domain::workspace_secrets::references;

/// A workload's network policy (ADR-169 D1).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(try_from = "NetworkPolicySpec", into = "NetworkPolicySpec")]
pub struct NetworkPolicy {
    pub egress: Vec<EgressRule>,
    pub peers: Vec<PeerRule>,
}

/// One rule that admits connections out of the run (ADR-169 D1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "EgressRuleSpec", into = "EgressRuleSpec")]
pub struct EgressRule {
    pub target: EgressTarget,
    /// The ports admitted. Empty only for a preset, whose hosts are on 443.
    pub ports: Vec<u16>,
    /// The frontend that serves the rule. `None` only for a preset and for
    /// `any_public_host`.
    pub protocol: Option<Protocol>,
    pub tls: TlsMode,
    /// Method and path prefixes, only with `tls: terminate` (D3).
    pub paths: Vec<PathRule>,
    /// A vault secret the network layer adds as a header, only with
    /// `tls: terminate` (D3).
    pub inject: Option<SecretInjection>,
}

/// What an egress rule admits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EgressTarget {
    Host(HostPattern),
    /// A named, operator-maintained list of hosts (D5).
    Preset(String),
    /// Any public host on the rule's ports, where the run's security context
    /// allows it (D1 rule 3, D2, D10).
    AnyPublicHost,
}

/// A host an egress rule names.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HostPattern {
    /// An exact name, lower case.
    Exact(String),
    /// `*.<suffix>`: exactly one label before `suffix`.
    Wildcard(String),
    /// An address, which only an operator's preset may name (D1 rule 2).
    Address(IpAddr),
}

// ADR-169 D1 rule 4.
/// Which frontend serves a rule.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// A TLS stream, routed by SNI and passed through.
    Tls,
    /// Plain or terminated HTTP.
    Http,
    /// An opaque stream to one declared host per port.
    Tcp,
    /// A stream to one declared host, for SSH.
    Ssh,
}

// ADR-169 D3.
/// Whether the network layer reads a TLS stream's plaintext.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TlsMode {
    #[default]
    Passthrough,
    Terminate,
}

/// A method and path prefix a terminated HTTP rule admits (ADR-169 D3).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PathRule {
    /// `None` admits every method.
    pub method: Option<String>,
    pub prefix: String,
}

// ADR-169 D3.
/// A vault secret added to each request as a header.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretInjection {
    pub header: String,
    /// The header's value, naming the secret as `((secret.PATH#FIELD))`; text
    /// around the reference is kept, as in `Bearer ((secret.PATH#FIELD))`.
    pub secret: String,
}

// ADR-169 D6.
/// Another container of the same run a workload may reach.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PeerRule {
    pub service: String,
    pub ports: Vec<u16>,
}

/// A policy's schema is the one a manifest writes.
impl JsonSchema for NetworkPolicy {
    fn schema_name() -> String {
        "NetworkPolicy".to_string()
    }

    fn json_schema(generator: &mut schemars::gen::SchemaGenerator) -> schemars::schema::Schema {
        NetworkPolicySpec::json_schema(generator)
    }
}

// ─── Reading and validation (D1 rule 5) ─────────────────────────────────────

/// A policy as a manifest writes it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetworkPolicySpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(with = "Vec<EgressRuleSpec>")]
    pub egress: Vec<EgressRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<PeerRule>,
}

/// The ports a manifest may open to any public host: those a connection
/// names its host on (AEGIS ADR-169, Update of 2026-12-24, item 1).
const ANY_PUBLIC_HOST_PORTS: [u16; 2] = [443, 80];

/// The refusal of `rule`, one for any public host, that takes another port.
fn any_public_host_port_refusal(rule: &EgressRule) -> Option<String> {
    rule.ports
        .iter()
        .find(|port| !ANY_PUBLIC_HOST_PORTS.contains(port))
        .map(|port| {
            format!(
                "a rule for any public host takes ports 443 and 80, not {port}: reach {port} with a rule that names its host"
            )
        })
}

/// An egress rule as a manifest writes it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EgressRuleSpec {
    /// A host by its name, `*.example.com` for each name directly under
    /// example.com, or `*` for any public host, with `ports` 443, 80 or both
    /// and nothing else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub any_public_host: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Protocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inject: Option<SecretInjection>,
}

impl TryFrom<NetworkPolicySpec> for NetworkPolicy {
    type Error = String;

    fn try_from(spec: NetworkPolicySpec) -> Result<Self, String> {
        let policy = NetworkPolicy {
            egress: spec.egress,
            peers: spec.peers,
        };
        policy.validate()?;
        Ok(policy)
    }
}

impl From<NetworkPolicy> for NetworkPolicySpec {
    fn from(policy: NetworkPolicy) -> Self {
        NetworkPolicySpec {
            egress: policy.egress,
            peers: policy.peers,
        }
    }
}

impl TryFrom<EgressRuleSpec> for EgressRule {
    type Error = String;

    fn try_from(spec: EgressRuleSpec) -> Result<Self, String> {
        let targets = [
            spec.host.is_some(),
            spec.preset.is_some(),
            spec.any_public_host.is_some(),
        ]
        .iter()
        .filter(|named| **named)
        .count();
        if targets != 1 {
            return Err(
                "an egress rule names exactly one of host, preset or any_public_host".to_string(),
            );
        }
        if let Some(name) = spec.preset {
            if !spec.ports.is_empty()
                || spec.protocol.is_some()
                || spec.tls.is_some()
                || !spec.paths.is_empty()
                || spec.inject.is_some()
            {
                return Err(format!(
                    "preset {name}: a preset names its own hosts, on 443 tls; give it nothing else"
                ));
            }
            if !is_label(&name) {
                return Err(format!("preset {name:?} is not a preset name"));
            }
            return Ok(EgressRule {
                target: EgressTarget::Preset(name),
                ports: Vec::new(),
                protocol: None,
                tls: TlsMode::Passthrough,
                paths: Vec::new(),
                inject: None,
            });
        }
        // `host: "*"` is the same rule, written as a host.
        let star = spec.host.as_deref().is_some_and(|host| host.trim() == "*");
        if let Some(any) = spec.any_public_host.or(star.then_some(true)) {
            if !any {
                return Err(
                    "any_public_host: false admits nothing; remove the rule instead".to_string(),
                );
            }
            if spec.protocol.is_some()
                || spec.tls.is_some()
                || !spec.paths.is_empty()
                || spec.inject.is_some()
            {
                return Err(
                    "any_public_host, or host \"*\", takes ports and nothing else; every connection under it is passed through"
                        .to_string(),
                );
            }
            let ports = checked_ports(&spec.ports, "any_public_host")?;
            return Ok(EgressRule {
                target: EgressTarget::AnyPublicHost,
                ports,
                protocol: None,
                tls: TlsMode::Passthrough,
                paths: Vec::new(),
                inject: None,
            });
        }
        let raw = spec.host.unwrap_or_default();
        let host = parse_host(&raw)?;
        let Some(protocol) = spec.protocol else {
            return Err(format!(
                "egress rule for {raw}: name its protocol: tls, http, tcp or ssh"
            ));
        };
        let ports = checked_ports(&spec.ports, &raw)?;
        let tls = spec.tls.unwrap_or_default();
        if tls == TlsMode::Terminate && protocol != Protocol::Http {
            return Err(format!(
                "egress rule for {raw}: tls: terminate serves protocol http only"
            ));
        }
        if !spec.paths.is_empty() && tls != TlsMode::Terminate {
            return Err(format!(
                "egress rule for {raw}: paths need tls: terminate; the network layer cannot read a path it passes through"
            ));
        }
        if spec.inject.is_some() && tls != TlsMode::Terminate {
            return Err(format!(
                "egress rule for {raw}: inject needs tls: terminate; the network layer cannot add a header it passes through"
            ));
        }
        if matches!(protocol, Protocol::Tcp | Protocol::Ssh)
            && matches!(host, HostPattern::Wildcard(_))
        {
            return Err(format!(
                "egress rule for {raw}: a {} rule names one host; a wildcard has no single host to splice to",
                protocol.as_str()
            ));
        }
        let paths = spec
            .paths
            .iter()
            .map(|p| parse_path_rule(&raw, p))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(inject) = &spec.inject {
            check_injection(&raw, &host, inject)?;
        }
        Ok(EgressRule {
            target: EgressTarget::Host(host),
            ports,
            protocol: Some(protocol),
            tls,
            paths,
            inject: spec.inject,
        })
    }
}

impl From<EgressRule> for EgressRuleSpec {
    fn from(rule: EgressRule) -> Self {
        let mut spec = EgressRuleSpec {
            ports: rule.ports,
            protocol: rule.protocol,
            tls: (rule.tls == TlsMode::Terminate).then_some(TlsMode::Terminate),
            paths: rule.paths.iter().map(PathRule::to_string).collect(),
            inject: rule.inject,
            ..Default::default()
        };
        match rule.target {
            EgressTarget::Host(host) => spec.host = Some(host.to_string()),
            EgressTarget::Preset(name) => spec.preset = Some(name),
            EgressTarget::AnyPublicHost => spec.any_public_host = Some(true),
        }
        spec
    }
}

impl NetworkPolicy {
    /// The policy that admits nothing (R2).
    pub fn deny_all() -> Self {
        Self::default()
    }

    /// Read a policy from its manifest form, with D1's refusals.
    pub fn from_spec(spec: NetworkPolicySpec) -> Result<Self, String> {
        Self::try_from(spec)
    }

    /// Why a manifest may not declare this policy, or `None` (AEGIS ADR-169,
    /// Update of 2026-12-24, items 1 and 4). Asked when a manifest is
    /// registered and not when a policy is read, so a context's `max_egress`
    /// and a manifest already stored still load.
    pub fn registration_refusal(&self) -> Option<String> {
        self.egress.iter().find_map(|rule| match &rule.target {
            EgressTarget::Host(host @ HostPattern::Wildcard(suffix)) if !suffix.contains('.') => {
                Some(format!(
                    "egress host {host}: a wildcard needs at least two labels after the star, as *.example.com; to reach any public host, write host: \"*\""
                ))
            }
            EgressTarget::AnyPublicHost => any_public_host_port_refusal(rule),
            _ => None,
        })
    }

    /// Why no step runs under this policy's rules for any public host: one
    /// takes a port other than 443 and 80, as a manifest stored before
    /// registration refused it may.
    pub fn any_public_host_refusal(&self) -> Option<String> {
        self.egress
            .iter()
            .filter(|rule| rule.target == EgressTarget::AnyPublicHost)
            .find_map(any_public_host_port_refusal)
    }

    /// Whether some rule admits any public host.
    pub fn admits_any_public_host(&self) -> bool {
        self.egress
            .iter()
            .any(|rule| rule.target == EgressTarget::AnyPublicHost)
    }

    /// The first rule that has its host's TLS ended at the network layer.
    pub fn terminate_rule(&self) -> Option<&EgressRule> {
        self.egress.iter().find(|r| r.tls == TlsMode::Terminate)
    }

    /// The `tls: terminate` rules that hold `host` on `port`, in order.
    pub fn terminate_rules(&self, host: &str, port: u16) -> Vec<EgressRule> {
        self.egress
            .iter()
            .filter(|rule| rule.tls == TlsMode::Terminate && rule.ports.contains(&port))
            .filter(|rule| matches!(&rule.target, EgressTarget::Host(h) if h.matches(host)))
            .cloned()
            .collect()
    }

    /// True when the policy admits no egress and no peer.
    pub fn is_empty(&self) -> bool {
        self.egress.is_empty() && self.peers.is_empty()
    }

    /// What a container's `NO_PROXY` names (D9): its own loopback, which the
    /// network layer's proxy cannot reach, and each service its peer rules
    /// name, which it reaches directly at the network layer's stream ports
    /// and which the proxy does not carry (D6).
    pub fn no_proxy(&self) -> String {
        let mut hosts = vec!["localhost", "127.0.0.1", "::1"];
        for peer in &self.peers {
            if !hosts.contains(&peer.service.as_str()) {
                hosts.push(&peer.service);
            }
        }
        hosts.join(",")
    }

    /// The refusals that span rules: one host per raw TCP port (D4) and
    /// peer rules that name a service and its ports (D6).
    fn validate(&self) -> Result<(), String> {
        let mut raw_ports: BTreeMap<u16, &HostPattern> = BTreeMap::new();
        for rule in &self.egress {
            let (EgressTarget::Host(host), Some(Protocol::Tcp | Protocol::Ssh)) =
                (&rule.target, rule.protocol)
            else {
                continue;
            };
            for port in &rule.ports {
                match raw_ports.get(port) {
                    Some(other) if *other != host => {
                        return Err(format!(
                            "ports {port} of {other} and {host}: a run reaches one host per raw TCP port; use tls where the client supports it"
                        ));
                    }
                    _ => {
                        raw_ports.insert(*port, host);
                    }
                }
            }
        }
        for peer in &self.peers {
            if !is_label(&peer.service) {
                return Err(format!(
                    "peer {:?}: name the run's service by its name",
                    peer.service
                ));
            }
            checked_ports(&peer.ports, &format!("peer {}", peer.service))?;
        }
        Ok(())
    }

    /// The policy a state runs under: the workflow's `spec.network` when the
    /// state declares none, the state's own when the workflow declares none,
    /// and otherwise the state's, refused when any of its rules is wider
    /// than the workflow's (D1: a state may narrow, never widen).
    pub fn for_state(
        workflow: Option<&NetworkPolicy>,
        state_name: &str,
        state: Option<&NetworkPolicy>,
    ) -> Result<NetworkPolicy, String> {
        match (workflow, state) {
            (None, None) => Ok(NetworkPolicy::deny_all()),
            (Some(workflow), None) => Ok(workflow.clone()),
            (None, Some(state)) => Ok(state.clone()),
            (Some(workflow), Some(state)) => {
                if let Some(rule) = state.egress.iter().find(|r| !workflow.admits_rule(r)) {
                    return Err(format!(
                        "state {state_name}'s egress rule {rule} is wider than the workflow's spec.network; a state may narrow it, never widen it"
                    ));
                }
                if let Some(peer) = state.peers.iter().find(|p| !workflow.admits_peer(p)) {
                    return Err(format!(
                        "state {state_name}'s peer rule {peer} is wider than the workflow's spec.network; a state may narrow it, never widen it"
                    ));
                }
                Ok(state.clone())
            }
        }
    }

    /// True when some rule of this policy admits everything `rule` admits.
    pub fn admits_rule(&self, rule: &EgressRule) -> bool {
        self.egress.iter().any(|wider| wider.covers(rule))
    }

    /// True when some peer rule of this policy admits everything `peer` does.
    pub fn admits_peer(&self, peer: &PeerRule) -> bool {
        self.peers.iter().any(|wider| {
            wider.service == peer.service && peer.ports.iter().all(|p| wider.ports.contains(p))
        })
    }

    /// What this policy and `outer` both admit: a child's policy within its
    /// parent's (ADR-172 D4), a policy within a caller's narrowing. Never
    /// wider than either. A preset meets only the same preset or
    /// `any_public_host`, so expand presets first where a host may be named
    /// both ways.
    pub fn within(&self, outer: &NetworkPolicy) -> NetworkPolicy {
        let mut within = NetworkPolicy::deny_all();
        for rule in &self.egress {
            for wider in &outer.egress {
                let Some(both) = rule.intersection(wider) else {
                    continue;
                };
                let kept = within
                    .egress
                    .iter()
                    .any(|rule| rule.target == both.target && rule.covers(&both));
                if !kept {
                    within.egress.push(both);
                }
            }
        }
        for peer in &self.peers {
            for wider in outer.peers.iter().filter(|p| p.service == peer.service) {
                let both = PeerRule {
                    service: peer.service.clone(),
                    ports: common_ports(&peer.ports, &wider.ports),
                };
                if !both.ports.is_empty() && !within.peers.contains(&both) {
                    within.peers.push(both);
                }
            }
        }
        within
    }

    /// The policy with each preset replaced by its hosts on 443 `tls` (D5),
    /// and the expansion, for the run's start event. A preset the catalogue
    /// does not hold is refused, naming it.
    pub fn expand_presets(
        &self,
        catalog: &PresetCatalog,
    ) -> Result<(NetworkPolicy, Vec<PresetExpansion>), String> {
        let mut egress = Vec::with_capacity(self.egress.len());
        let mut expansions = Vec::new();
        for rule in &self.egress {
            let EgressTarget::Preset(name) = &rule.target else {
                egress.push(rule.clone());
                continue;
            };
            let hosts = catalog.hosts(name).ok_or_else(|| {
                format!(
                    "preset {name} is not one of this node's presets: {}",
                    catalog.names().join(", ")
                )
            })?;
            for host in hosts {
                egress.push(EgressRule {
                    target: EgressTarget::Host(host.clone()),
                    ports: vec![443],
                    protocol: Some(Protocol::Tls),
                    tls: TlsMode::Passthrough,
                    paths: Vec::new(),
                    inject: None,
                });
            }
            expansions.push(PresetExpansion {
                preset: name.clone(),
                hosts: hosts.iter().map(HostPattern::to_string).collect(),
            });
        }
        Ok((
            NetworkPolicy {
                egress,
                peers: self.peers.clone(),
            },
            expansions,
        ))
    }
}

impl EgressRule {
    /// True when a terminated request of `method` to `path` is within this
    /// rule's `paths` (D3). A path the upstream could read as another one, by
    /// a dot segment or an encoded separator, is within none.
    pub fn admits_request(&self, method: &str, path: &str) -> bool {
        self.paths.is_empty()
            || (is_plain_path(path) && self.paths.iter().any(|p| p.admits(method, path)))
    }

    /// True when this rule admits every connection `narrower` admits.
    pub fn covers(&self, narrower: &EgressRule) -> bool {
        let ports = narrower.ports.iter().all(|p| self.ports.contains(p));
        match (&self.target, &narrower.target) {
            (EgressTarget::AnyPublicHost, EgressTarget::Preset(_)) => self.ports.contains(&443),
            (EgressTarget::AnyPublicHost, EgressTarget::Host(HostPattern::Address(_))) => false,
            (EgressTarget::AnyPublicHost, _) => ports && narrower.tls == TlsMode::Passthrough,
            (EgressTarget::Preset(a), EgressTarget::Preset(b)) => a == b,
            (EgressTarget::Host(wide), EgressTarget::Host(narrow)) => {
                ports
                    && self.protocol == narrower.protocol
                    && self.tls == narrower.tls
                    && (narrower.inject.is_none() || narrower.inject == self.inject)
                    // No paths admits every path; a narrower rule with
                    // none is then wider than one that names some.
                    && (self.paths.is_empty()
                        || (!narrower.paths.is_empty()
                            && narrower
                                .paths
                                .iter()
                                .all(|p| self.paths.iter().any(|w| w.covers(p)))))
                    && wide.covers(narrow)
            }
            _ => false,
        }
    }

    /// The rule admitting what this rule and `other` both admit, or `None`
    /// where they share nothing.
    fn intersection(&self, other: &EgressRule) -> Option<EgressRule> {
        if self.covers(other) {
            return Some(other.clone());
        }
        if other.covers(self) {
            return Some(self.clone());
        }
        let ports = common_ports(&self.ports, &other.ports);
        if ports.is_empty() || self.tls != other.tls {
            return None;
        }
        let (target, protocol) = match (&self.target, &other.target) {
            (EgressTarget::AnyPublicHost, EgressTarget::AnyPublicHost) => {
                (EgressTarget::AnyPublicHost, None)
            }
            // `any_public_host` passes every connection through, and an
            // operator's address is not a public host.
            (EgressTarget::AnyPublicHost, EgressTarget::Host(host))
            | (EgressTarget::Host(host), EgressTarget::AnyPublicHost)
                if self.tls == TlsMode::Passthrough && !matches!(host, HostPattern::Address(_)) =>
            {
                (
                    EgressTarget::Host(host.clone()),
                    self.protocol.or(other.protocol),
                )
            }
            (EgressTarget::Host(a), EgressTarget::Host(b)) if self.protocol == other.protocol => {
                let host = if a.covers(b) {
                    b
                } else if b.covers(a) {
                    a
                } else {
                    return None;
                };
                (EgressTarget::Host(host.clone()), self.protocol)
            }
            _ => return None,
        };
        // No paths is every path.
        let paths = match (self.paths.is_empty(), other.paths.is_empty()) {
            (true, _) => other.paths.clone(),
            (_, true) => self.paths.clone(),
            _ => {
                let mut paths: Vec<PathRule> = Vec::new();
                for a in &self.paths {
                    for b in &other.paths {
                        if let Some(both) = a.intersection(b) {
                            if !paths.contains(&both) {
                                paths.push(both);
                            }
                        }
                    }
                }
                if paths.is_empty() {
                    return None;
                }
                paths
            }
        };
        Some(EgressRule {
            target,
            ports,
            protocol,
            tls: self.tls,
            paths,
            // A credential only one side adds is not one both do.
            inject: self
                .inject
                .clone()
                .filter(|inject| other.inject.as_ref() == Some(inject)),
        })
    }
}

/// The ports in both `a` and `b`, in `a`'s order.
fn common_ports(a: &[u16], b: &[u16]) -> Vec<u16> {
    a.iter().copied().filter(|port| b.contains(port)).collect()
}

impl HostPattern {
    /// True when this pattern matches every name `narrower` matches.
    pub fn covers(&self, narrower: &HostPattern) -> bool {
        match (self, narrower) {
            (a, b) if a == b => true,
            (HostPattern::Wildcard(_), HostPattern::Exact(name)) => self.matches(name),
            _ => false,
        }
    }

    /// True when `name` is this pattern's host: case-insensitive, and a
    /// wildcard matches exactly one label before its suffix.
    pub fn matches(&self, name: &str) -> bool {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        match self {
            HostPattern::Exact(host) => *host == name,
            HostPattern::Wildcard(suffix) => name
                .strip_suffix(suffix.as_str())
                .and_then(|head| head.strip_suffix('.'))
                .is_some_and(|label| !label.is_empty() && !label.contains('.')),
            HostPattern::Address(_) => false,
        }
    }
}

impl PathRule {
    /// True when this rule admits every request `narrower` admits.
    pub fn covers(&self, narrower: &PathRule) -> bool {
        (self.method.is_none() || self.method == narrower.method)
            && narrower.prefix.starts_with(&self.prefix)
    }

    /// The requests both this rule and `other` admit, or `None`.
    fn intersection(&self, other: &PathRule) -> Option<PathRule> {
        let method = match (&self.method, &other.method) {
            (Some(a), Some(b)) if a != b => return None,
            (a, b) => a.clone().or_else(|| b.clone()),
        };
        let prefix = if self.prefix.starts_with(&other.prefix) {
            &self.prefix
        } else if other.prefix.starts_with(&self.prefix) {
            &other.prefix
        } else {
            return None;
        };
        Some(PathRule {
            method,
            prefix: prefix.clone(),
        })
    }

    /// True when a request of `method` to `path` is admitted.
    pub fn admits(&self, method: &str, path: &str) -> bool {
        self.method
            .as_deref()
            .is_none_or(|m| m.eq_ignore_ascii_case(method))
            && path.starts_with(&self.prefix)
    }
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Tls => "tls",
            Protocol::Http => "http",
            Protocol::Tcp => "tcp",
            Protocol::Ssh => "ssh",
        }
    }
}

impl fmt::Display for HostPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostPattern::Exact(host) => f.write_str(host),
            HostPattern::Wildcard(suffix) => write!(f, "*.{suffix}"),
            HostPattern::Address(address) => write!(f, "{address}"),
        }
    }
}

impl fmt::Display for PathRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.method {
            Some(method) => write!(f, "{method} {}", self.prefix),
            None => f.write_str(&self.prefix),
        }
    }
}

impl fmt::Display for EgressRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ports = self
            .ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        match &self.target {
            EgressTarget::Preset(name) => write!(f, "preset {name}"),
            EgressTarget::AnyPublicHost => write!(f, "any public host on {ports}"),
            EgressTarget::Host(host) => {
                write!(f, "{host}:{ports}")?;
                if let Some(protocol) = self.protocol {
                    write!(f, " {}", protocol.as_str())?;
                }
                if self.tls == TlsMode::Terminate {
                    f.write_str(" terminated")?;
                }
                // The reference, never the value.
                if let Some(inject) = &self.inject {
                    write!(f, " injecting {} from {}", inject.header, inject.secret)?;
                }
                Ok(())
            }
        }
    }
}

impl fmt::Display for PeerRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ports = self
            .ports
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(",");
        write!(f, "{}:{ports}", self.service)
    }
}

/// The headers `inject` cannot set: each is the connection's own, or says
/// where the request goes.
const UNINJECTABLE_HEADERS: &[&str] = &[
    "connection",
    "content-length",
    "expect",
    "host",
    "keep-alive",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// An injection's refusals (D3): it is for one named host, sets a header a
/// request can carry, and names its secret by reference. No refusal repeats
/// what was written where the reference belongs, which may be a secret.
fn check_injection(raw: &str, host: &HostPattern, inject: &SecretInjection) -> Result<(), String> {
    if !matches!(host, HostPattern::Exact(_)) {
        return Err(format!(
            "egress rule for {raw}: inject names one host; a wildcard would send the secret to every host it covers"
        ));
    }
    let header = inject.header.trim();
    let named = references(&inject.secret).is_ok_and(|found| !found.is_empty());
    if header.is_empty() || !named {
        return Err(format!(
            "egress rule for {raw}: inject names a header and a ((secret.PATH#FIELD))"
        ));
    }
    let token = header
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !token || UNINJECTABLE_HEADERS.contains(&header.to_ascii_lowercase().as_str()) {
        return Err(format!(
            "egress rule for {raw}: {header:?} is not a header inject can set"
        ));
    }
    Ok(())
}

/// True when every reader of `path` reads the same one.
fn is_plain_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    !["%2e", "%2f", "%5c", "\\"]
        .iter()
        .any(|encoded| lower.contains(encoded))
        && !path.split('/').any(|segment| matches!(segment, "." | ".."))
}

fn checked_ports(ports: &[u16], what: &str) -> Result<Vec<u16>, String> {
    if ports.is_empty() {
        return Err(format!("egress rule for {what}: name its ports"));
    }
    if ports.contains(&0) {
        return Err(format!("egress rule for {what}: port 0 is not a port"));
    }
    let mut ports = ports.to_vec();
    ports.sort_unstable();
    ports.dedup();
    Ok(ports)
}

/// A DNS label: 1 to 63 of `a-z`, `0-9` and `-`, not starting or ending
/// with `-`.
fn is_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

fn is_host_name(name: &str) -> bool {
    name.len() <= 253 && name.split('.').all(is_label)
}

/// A host as a manifest names it (D1 rules 2 and 3).
pub fn parse_host(raw: &str) -> Result<HostPattern, String> {
    let host = raw.trim().to_ascii_lowercase();
    if host.is_empty() {
        return Err("an egress rule's host is empty".to_string());
    }
    if host == "*" {
        return Err(
            "egress host \"*\" admits every host: write any_public_host: true with explicit ports"
                .to_string(),
        );
    }
    let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
    if unbracketed.parse::<IpAddr>().is_ok() {
        return Err(format!(
            "egress host {raw} is an address: declare the host's name; the NAL resolves it"
        ));
    }
    if let Some(suffix) = host.strip_prefix("*.") {
        if suffix.contains('*') || !is_host_name(suffix) {
            return Err(format!(
                "egress host {raw}: a wildcard covers exactly one leading label, as *.example.com"
            ));
        }
        return Ok(HostPattern::Wildcard(suffix.to_string()));
    }
    if host.contains('*') {
        return Err(format!(
            "egress host {raw}: a wildcard covers exactly one leading label, as *.example.com"
        ));
    }
    if !is_host_name(&host) {
        return Err(format!("egress host {raw} is not a host name"));
    }
    Ok(HostPattern::Exact(host))
}

fn parse_path_rule(host: &str, raw: &str) -> Result<PathRule, String> {
    let (method, prefix) = match raw.split_once(' ') {
        Some((method, prefix)) => (Some(method.trim().to_ascii_uppercase()), prefix.trim()),
        None => (None, raw.trim()),
    };
    if !prefix.starts_with('/') {
        return Err(format!(
            "egress rule for {host}: path {raw:?} is a path prefix starting with /, optionally after a method"
        ));
    }
    if method
        .as_deref()
        .is_some_and(|m| m.is_empty() || !m.bytes().all(|b| b.is_ascii_uppercase()))
    {
        return Err(format!(
            "egress rule for {host}: path {raw:?} names a method that is not one"
        ));
    }
    Ok(PathRule {
        method,
        prefix: prefix.to_string(),
    })
}

// ─── Presets (D5) ───────────────────────────────────────────────────────────

/// The built-in presets: each a registry's exact hosts, on 443 `tls`.
pub const BUILT_IN_PRESETS: &[(&str, &[&str])] = &[
    ("npm", &["registry.npmjs.org"]),
    (
        "crates",
        &["index.crates.io", "static.crates.io", "crates.io"],
    ),
    ("pypi", &["pypi.org", "files.pythonhosted.org"]),
    ("go", &["proxy.golang.org", "sum.golang.org"]),
    ("rubygems", &["rubygems.org", "index.rubygems.org"]),
    ("maven", &["repo.maven.apache.org", "repo1.maven.org"]),
    ("ghcr", &["ghcr.io", "pkg-containers.githubusercontent.com"]),
    (
        "docker-hub",
        &[
            "registry-1.docker.io",
            "auth.docker.io",
            "production.cloudflare.docker.com",
        ],
    ),
    ("apt-debian", &["deb.debian.org", "security.debian.org"]),
    // Alpine's images name one of the two in /etc/apk/repositories: newer
    // ones the first, older ones the second.
    (
        "apk-alpine",
        &["cdn.alpinelinux.org", "dl-cdn.alpinelinux.org"],
    ),
];

/// One preset's expansion, recorded in the run's start event (D5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetExpansion {
    pub preset: String,
    pub hosts: Vec<String>,
}

/// A node's presets: the built-ins, with the operator's
/// `spec.network_layer.presets` added or replacing them by name.
#[derive(Debug, Clone)]
pub struct PresetCatalog {
    presets: BTreeMap<String, Vec<HostPattern>>,
}

impl Default for PresetCatalog {
    fn default() -> Self {
        Self::built_in()
    }
}

impl PresetCatalog {
    /// The built-in presets alone.
    pub fn built_in() -> Self {
        let presets = BUILT_IN_PRESETS
            .iter()
            .map(|(name, hosts)| {
                (
                    name.to_string(),
                    hosts
                        .iter()
                        .map(|h| HostPattern::Exact(h.to_string()))
                        .collect(),
                )
            })
            .collect();
        Self { presets }
    }

    /// The built-ins with the operator's presets. An operator's host may be
    /// a name, a one-label wildcard or, unlike a manifest's, an address.
    pub fn with_operator(operator: &HashMap<String, Vec<String>>) -> Result<Self, String> {
        let mut catalog = Self::built_in();
        for (name, hosts) in operator {
            if !is_label(name) {
                return Err(format!(
                    "spec.network_layer.presets: {name:?} is not a preset name"
                ));
            }
            if hosts.is_empty() {
                return Err(format!(
                    "spec.network_layer.presets.{name}: name the preset's hosts"
                ));
            }
            let mut parsed = Vec::with_capacity(hosts.len());
            for host in hosts {
                let unbracketed = host.trim().trim_start_matches('[').trim_end_matches(']');
                if let Ok(address) = unbracketed.parse::<IpAddr>() {
                    parsed.push(HostPattern::Address(address));
                    continue;
                }
                parsed.push(
                    parse_host(host)
                        .map_err(|e| format!("spec.network_layer.presets.{name}: {e}"))?,
                );
            }
            catalog.presets.insert(name.clone(), parsed);
        }
        Ok(catalog)
    }

    /// The hosts of the preset `name`.
    pub fn hosts(&self, name: &str) -> Option<&[HostPattern]> {
        self.presets.get(name).map(Vec::as_slice)
    }

    /// The names of the presets, in order.
    pub fn names(&self) -> Vec<&str> {
        self.presets.keys().map(String::as_str).collect()
    }
}
