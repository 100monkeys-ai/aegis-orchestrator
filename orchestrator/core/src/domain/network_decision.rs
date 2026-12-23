// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The network layer's decision core (AEGIS ADR-169 D2, D3, D4, D7)
//!
//! Transport-independent, as AegisFSAL is for files: each frontend (DNS, the
//! SNI router, the CONNECT proxy, the stream ports) asks this core whether a
//! container's connection is admitted, and dials only the address the core
//! resolved and pinned.
//!
//! - **D2:** a state's declared policy is bounded by its run's security
//!   context; a rule outside the ceiling is refused at run start, naming
//!   the rule and the context.
//! - **D3/D4:** a connection is admitted by exactly one rule of the
//!   container's effective policy, by host, port and protocol.
//! - **D7:** names are resolved by the network layer itself; an answer in a
//!   private, loopback, link-local, CGNAT, multicast or reserved range is
//!   refused unless the operator lists the name in `internal_hosts`, and the
//!   address resolved is the one dialled for the connection's life.

use crate::domain::network_policy::{
    EgressRule, EgressTarget, HostPattern, NetworkPolicy, Protocol, TlsMode,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

// ─── D2: the security context's ceiling ─────────────────────────────────────

/// What a security context lets its runs declare (ADR-169 D2).
///
/// A context with no `network` admits no egress at all: deny by default
/// (R2) holds at the ceiling as it does in the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkCeiling {
    /// The widest rules a run may declare, or `any`.
    #[serde(default)]
    pub max_egress: MaxEgress,
    /// Whether a run may declare `any_public_host`.
    #[serde(default)]
    pub allow_any_public_host: bool,
    /// Whether a run may declare `tls: terminate`.
    #[serde(default)]
    pub allow_tls_terminate: bool,
}

/// Whether the run's workflow holds a per-workflow `any_public_host` grant
/// on the run's context: a row of `network_any_public_host_grants`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnyPublicHostGrant {
    None,
    Granted,
}

/// A ceiling's `max_egress`: a list of rules, or `any`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MaxEgress {
    Any,
    Rules(Vec<EgressRule>),
}

impl Default for MaxEgress {
    fn default() -> Self {
        MaxEgress::Rules(Vec::new())
    }
}

impl Serialize for MaxEgress {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            MaxEgress::Any => serializer.serialize_str("any"),
            MaxEgress::Rules(rules) => rules.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for MaxEgress {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Word(String),
            Rules(Vec<EgressRule>),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Word(word) if word == "any" => Ok(MaxEgress::Any),
            Raw::Word(word) => Err(serde::de::Error::custom(format!(
                "max_egress is a list of egress rules or `any`, not {word:?}"
            ))),
            Raw::Rules(rules) => Ok(MaxEgress::Rules(rules)),
        }
    }
}

impl NetworkCeiling {
    /// The ceiling that admits any rule a manifest can declare.
    pub fn unbounded() -> Self {
        NetworkCeiling {
            max_egress: MaxEgress::Any,
            allow_any_public_host: true,
            allow_tls_terminate: true,
        }
    }

    /// The policy `declared` runs under in the context `context`: the
    /// declared policy, every rule of which the ceiling admits, or the
    /// refusal of the first rule it does not, naming the rule and the
    /// context. Presets are expanded before this is asked, so the ceiling
    /// bounds the hosts a preset names, not its name. Peer rules stay inside
    /// the run and are not bounded by the context. `granted` says whether a
    /// row of `network_any_public_host_grants` pairs the context with the
    /// run's workflow (ADR-169, Update of 2026-12-19 on where the grants
    /// live).
    pub fn bound(
        &self,
        context: &str,
        granted: AnyPublicHostGrant,
        declared: &NetworkPolicy,
    ) -> Result<NetworkPolicy, String> {
        for rule in &declared.egress {
            if let Some(why) = self.refusal(granted, rule) {
                return Err(format!(
                    "egress rule {rule} is outside security context {context}'s network ceiling: {why}"
                ));
            }
        }
        Ok(declared.clone())
    }

    fn refusal(&self, granted: AnyPublicHostGrant, rule: &EgressRule) -> Option<&'static str> {
        if rule.target == EgressTarget::AnyPublicHost
            && !self.allow_any_public_host
            && granted == AnyPublicHostGrant::None
        {
            return Some("it does not allow any_public_host for this workflow");
        }
        if rule.tls == TlsMode::Terminate && !self.allow_tls_terminate {
            return Some("it does not allow tls: terminate");
        }
        match &self.max_egress {
            MaxEgress::Any => None,
            MaxEgress::Rules(rules) if rules.iter().any(|wider| wider.covers(rule)) => None,
            MaxEgress::Rules(_) => Some("no rule of its max_egress admits it"),
        }
    }
}

// ─── D7: destinations ───────────────────────────────────────────────────────

/// Why a destination address is refused (ADR-169 D7).
pub fn forbidden_range(address: IpAddr) -> Option<&'static str> {
    match address {
        IpAddr::V4(v4) => forbidden_v4(v4),
        IpAddr::V6(v6) => forbidden_v6(v6),
    }
}

fn forbidden_v4(a: Ipv4Addr) -> Option<&'static str> {
    let [o0, o1, o2, _] = a.octets();
    if a.is_loopback() {
        Some("loopback")
    } else if a.is_private() {
        Some("private")
    } else if a.is_link_local() {
        Some("link-local")
    } else if o0 == 100 && (o1 & 0xc0) == 64 {
        Some("CGNAT")
    } else if a.is_multicast() {
        Some("multicast")
    } else if a.is_unspecified()
        || o0 == 0
        || a.is_broadcast()
        || o0 >= 240
        || (o0 == 192 && o1 == 0 && o2 == 0)
        || (o0 == 192 && o1 == 0 && o2 == 2)
        || (o0 == 198 && o1 == 51 && o2 == 100)
        || (o0 == 203 && o1 == 0 && o2 == 113)
        || (o0 == 198 && (o1 & 0xfe) == 18)
        || (o0 == 192 && o1 == 88 && o2 == 99)
    {
        Some("reserved")
    } else {
        None
    }
}

fn forbidden_v6(a: Ipv6Addr) -> Option<&'static str> {
    if let Some(v4) = a.to_ipv4_mapped() {
        return forbidden_v4(v4);
    }
    let s = a.segments();
    // NAT64 (64:ff9b::/96) carries an IPv4 address in its last 32 bits.
    if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
        let v4 = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
        return forbidden_v4(v4);
    }
    if a.is_loopback() {
        Some("loopback")
    } else if a.is_unspecified() {
        Some("reserved")
    } else if (s[0] & 0xfe00) == 0xfc00 {
        Some("private")
    } else if (s[0] & 0xffc0) == 0xfe80 {
        Some("link-local")
    } else if a.is_multicast() {
        Some("multicast")
    } else if s[0] == 0x2001 && s[1] == 0x0db8 {
        Some("reserved")
    } else if (s[0] & 0xe000) != 0x2000 {
        // Outside 2000::/3, the global unicast space.
        Some("reserved")
    } else {
        None
    }
}

/// The names an operator lets resolve to internal addresses
/// (`spec.network_layer.internal_hosts`, ADR-169 D7).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InternalHosts(BTreeSet<String>);

impl InternalHosts {
    pub fn new<I: IntoIterator<Item = S>, S: AsRef<str>>(names: I) -> Self {
        Self(
            names
                .into_iter()
                .map(|n| n.as_ref().trim_end_matches('.').to_ascii_lowercase())
                .collect(),
        )
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0
            .contains(&name.trim_end_matches('.').to_ascii_lowercase())
    }
}

/// The address a connection to `name` dials: the first of the resolver's
/// answers that is not in a refused range, or `internal_hosts` lists the
/// name, pinned for the connection's life. Refused when no answer is left.
pub fn pin_address(
    name: &str,
    answers: &[IpAddr],
    internal: &InternalHosts,
) -> Result<IpAddr, DenyReason> {
    if internal.contains(name) {
        return answers.first().copied().ok_or(DenyReason::NotResolved);
    }
    if answers.is_empty() {
        return Err(DenyReason::NotResolved);
    }
    answers
        .iter()
        .copied()
        .find(|a| forbidden_range(*a).is_none())
        .ok_or(DenyReason::PrivateAddress)
}

// ─── D3, D4: the decision ───────────────────────────────────────────────────

/// What a frontend saw of a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectTarget {
    /// A TLS ClientHello on `port`, with its SNI if it had one, whether it
    /// offered Encrypted ClientHello, and the `CONNECT` target when it came
    /// through the proxy.
    Tls {
        port: u16,
        sni: Option<String>,
        ech: bool,
        connect_host: Option<String>,
    },
    /// Plain HTTP to `host` on `port`.
    Http { host: String, port: u16 },
    /// A `CONNECT host:port` whose stream is not TLS.
    Connect { host: String, port: u16 },
    /// A raw stream to the network layer's own `port`, which a `tcp` or
    /// `ssh` rule binds to one host.
    Stream { port: u16 },
}

/// Why a connection is refused (ADR-169 D11's reasons).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenyReason {
    NotInPolicy,
    OutsideContext,
    PrivateAddress,
    NoSni,
    SniMismatch,
    Ech,
    Rebinding,
    /// The name resolved to nothing.
    NotResolved,
}

impl DenyReason {
    pub fn as_str(self) -> &'static str {
        match self {
            DenyReason::NotInPolicy => "not_in_policy",
            DenyReason::OutsideContext => "outside_context",
            DenyReason::PrivateAddress => "private_address",
            DenyReason::NoSni => "no_sni",
            DenyReason::SniMismatch => "sni_mismatch",
            DenyReason::Ech => "ech",
            DenyReason::Rebinding => "rebinding",
            DenyReason::NotResolved => "not_resolved",
        }
    }
}

impl fmt::Display for DenyReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A frontend's answer: dial `host` on `port` under `rule`, or refuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow {
        /// The rule that admitted the connection, as written.
        rule: String,
        /// The name to resolve, or the operator preset's address.
        host: Destination,
        port: u16,
        protocol: Option<Protocol>,
        tls: TlsMode,
    },
    Deny {
        host: Option<String>,
        port: u16,
        reason: DenyReason,
    },
}

/// Where an admitted connection goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    Name(String),
    Address(IpAddr),
}

impl fmt::Display for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Destination::Name(name) => f.write_str(name),
            Destination::Address(address) => write!(f, "{address}"),
        }
    }
}

/// The transport-independent core every frontend asks (ADR-169's
/// `NetworkDecision`).
pub trait NetworkDecision {
    fn decide(&self, target: &ConnectTarget) -> Decision;
}

impl NetworkDecision for NetworkPolicy {
    fn decide(&self, target: &ConnectTarget) -> Decision {
        match target {
            ConnectTarget::Tls {
                port,
                sni,
                ech,
                connect_host,
            } => {
                let port = *port;
                if *ech {
                    return deny(sni.clone().or(connect_host.clone()), port, DenyReason::Ech);
                }
                let Some(sni) = sni.as_deref().map(normalise) else {
                    return deny(connect_host.clone(), port, DenyReason::NoSni);
                };
                if let Some(connect) = connect_host.as_deref().map(normalise) {
                    if connect != sni {
                        return deny(Some(sni), port, DenyReason::SniMismatch);
                    }
                }
                self.admit_name(&sni, port, &[Protocol::Tls], TlsMode::Terminate)
            }
            ConnectTarget::Http { host, port } => {
                self.admit_name(
                    &normalise(host),
                    *port,
                    &[Protocol::Http],
                    TlsMode::Passthrough,
                )
            }
            ConnectTarget::Connect { host, port } => self.admit_name(
                &normalise(host),
                *port,
                &[Protocol::Tcp, Protocol::Ssh, Protocol::Http],
                TlsMode::Passthrough,
            ),
            ConnectTarget::Stream { port } => self.admit_stream(*port),
        }
    }
}

impl NetworkPolicy {
    /// Whether the run's DNS answers `name` with the network layer's own
    /// address: some rule admits it on some port (D7).
    pub fn admits_name(&self, name: &str) -> bool {
        let name = normalise(name);
        self.egress.iter().any(|rule| match &rule.target {
            EgressTarget::AnyPublicHost => true,
            EgressTarget::Host(host) => host.matches(&name),
            EgressTarget::Preset(_) => false,
        })
    }

    /// The `tcp` or `ssh` rule's host for the stream port `port` (D4).
    pub fn stream_host(&self, port: u16) -> Option<&HostPattern> {
        self.egress
            .iter()
            .find_map(|rule| match (&rule.target, rule.protocol) {
                (EgressTarget::Host(host), Some(Protocol::Tcp | Protocol::Ssh))
                    if rule.ports.contains(&port) =>
                {
                    Some(host)
                }
                _ => None,
            })
    }

    /// Every port a frontend must listen on for this policy, with the
    /// protocol it serves there.
    pub fn listen_ports(&self) -> BTreeSet<(u16, Protocol)> {
        let mut ports = BTreeSet::new();
        for rule in &self.egress {
            let protocol = rule.protocol.unwrap_or(Protocol::Tls);
            let ports_of = if rule.ports.is_empty() {
                vec![443]
            } else {
                rule.ports.clone()
            };
            for port in ports_of {
                ports.insert((port, protocol));
            }
        }
        ports
    }

    /// The first rule that admits `name` on `port` by one of `protocols`. A
    /// `tls: terminate` rule admits a TLS stream alone, which is what
    /// `TlsMode::Terminate` says the caller has: its host is never reached in
    /// the clear.
    fn admit_name(
        &self,
        name: &str,
        port: u16,
        protocols: &[Protocol],
        stream: TlsMode,
    ) -> Decision {
        for rule in &self.egress {
            if !rule.ports.contains(&port) {
                continue;
            }
            let protocol_fits = match rule.protocol {
                None => rule.target == EgressTarget::AnyPublicHost,
                Some(_) if rule.tls == TlsMode::Terminate => stream == TlsMode::Terminate,
                Some(p) => protocols.contains(&p),
            };
            if !protocol_fits {
                continue;
            }
            let destination = match &rule.target {
                EgressTarget::AnyPublicHost => Destination::Name(name.to_string()),
                EgressTarget::Host(HostPattern::Address(address)) => {
                    if name != address.to_string() {
                        continue;
                    }
                    Destination::Address(*address)
                }
                EgressTarget::Host(host) if host.matches(name) => {
                    Destination::Name(name.to_string())
                }
                _ => continue,
            };
            return Decision::Allow {
                rule: rule.to_string(),
                host: destination,
                port,
                protocol: rule.protocol,
                tls: rule.tls,
            };
        }
        deny(Some(name.to_string()), port, DenyReason::NotInPolicy)
    }

    fn admit_stream(&self, port: u16) -> Decision {
        for rule in &self.egress {
            let (EgressTarget::Host(host), Some(protocol @ (Protocol::Tcp | Protocol::Ssh))) =
                (&rule.target, rule.protocol)
            else {
                continue;
            };
            if !rule.ports.contains(&port) {
                continue;
            }
            let host = match host {
                HostPattern::Exact(name) => Destination::Name(name.clone()),
                HostPattern::Address(address) => Destination::Address(*address),
                HostPattern::Wildcard(_) => continue,
            };
            return Decision::Allow {
                rule: rule.to_string(),
                host,
                port,
                protocol: Some(protocol),
                tls: TlsMode::Passthrough,
            };
        }
        deny(None, port, DenyReason::NotInPolicy)
    }
}

fn deny(host: Option<String>, port: u16, reason: DenyReason) -> Decision {
    Decision::Deny { host, port, reason }
}

fn normalise(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}
