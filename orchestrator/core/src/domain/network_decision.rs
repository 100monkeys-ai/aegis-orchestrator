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
//!   address resolved is the one dialled for the connection's life. A
//!   connection no rule names the host of (`any_public_host`, a wildcard) has
//!   no use of `internal_hosts` and reaches none of `own_addresses`.

use crate::domain::network_policy::{
    EgressRule, EgressRuleSpec, EgressTarget, HostPattern, NetworkPolicy, Protocol, TlsMode,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

// ─── D2: the security context's ceiling ─────────────────────────────────────

/// What a security context lets its runs declare.
///
/// A context with no `network` admits no egress at all: deny by default
/// holds at the ceiling as it does in the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetworkCeiling {
    /// The widest rules a run may declare, or `any`.
    #[serde(default)]
    #[schemars(with = "MaxEgressWritten")]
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

/// The forms [`MaxEgress`] is written in, for its schema alone.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum MaxEgressWritten {
    Any(AnyEgress),
    Rules(Vec<EgressRuleSpec>),
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)]
enum AnyEgress {
    Any,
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

/// NAT64 (64:ff9b::/96) carries an IPv4 address in its last 32 bits.
fn nat64_v4(a: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = a.segments();
    (s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0])
        .then(|| Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8))
}

fn forbidden_v6(a: Ipv6Addr) -> Option<&'static str> {
    if let Some(v4) = a.to_ipv4_mapped() {
        return forbidden_v4(v4);
    }
    if let Some(v4) = nat64_v4(a) {
        return forbidden_v4(v4);
    }
    let s = a.segments();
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
    } else if s[0] == 0x2002 || (s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8)) {
        // 6to4, Teredo and documentation. The first two carry another
        // address inside them.
        Some("reserved")
    } else if (s[0] & 0xe000) != 0x2000 {
        // Outside 2000::/3, the global unicast space.
        Some("reserved")
    } else {
        None
    }
}

/// What an operator says of its own network (ADR-169 D7): the names it lets
/// resolve to internal addresses (`spec.network_layer.internal_hosts`), and
/// the public addresses of its own servers
/// (`spec.network_layer.own_addresses`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InternalHosts {
    names: BTreeSet<String>,
    own: BTreeSet<IpAddr>,
}

impl InternalHosts {
    pub fn new<I: IntoIterator<Item = S>, S: AsRef<str>>(names: I) -> Self {
        Self {
            names: names
                .into_iter()
                .map(|n| n.as_ref().trim_end_matches('.').to_ascii_lowercase())
                .collect(),
            own: BTreeSet::new(),
        }
    }

    /// With the operator's own public addresses.
    pub fn with_own_addresses<I: IntoIterator<Item = IpAddr>>(mut self, own: I) -> Self {
        self.own = own.into_iter().map(reached).collect();
        self
    }

    /// Whether the operator names any public address of its own servers.
    pub fn names_own_addresses(&self) -> bool {
        !self.own.is_empty()
    }

    fn is_own(&self, address: IpAddr) -> bool {
        self.own.contains(&reached(address))
    }

    pub fn contains(&self, name: &str) -> bool {
        self.names
            .contains(&name.trim_end_matches('.').to_ascii_lowercase())
    }
}

/// The address a connection to `address` reaches: the IPv4 address an
/// IPv4-mapped or NAT64 address carries, else the address itself.
fn reached(address: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = address else {
        return address;
    };
    v6.to_ipv4_mapped()
        .or_else(|| nat64_v4(v6))
        .map_or(address, IpAddr::V4)
}

/// The address a connection to `name` dials: the first of the resolver's
/// answers that is not in a refused range, or `internal_hosts` lists the
/// name, pinned for the connection's life. Refused when no answer is left.
///
/// `by_name` says a rule names the host exactly. A connection admitted by
/// `any_public_host` or a wildcard has no use of `internal_hosts`, and no
/// answer that is one of the operator's own addresses is left to it (AEGIS
/// ADR-169, Update of 2026-12-24, item 5).
pub fn pin_address(
    name: &str,
    answers: &[IpAddr],
    internal: &InternalHosts,
    by_name: bool,
) -> Result<IpAddr, DenyReason> {
    if by_name && internal.contains(name) {
        return answers.first().copied().ok_or(DenyReason::NotResolved);
    }
    if answers.is_empty() {
        return Err(DenyReason::NotResolved);
    }
    let mut refused = DenyReason::PrivateAddress;
    for address in answers.iter().copied() {
        if forbidden_range(address).is_some() {
            continue;
        }
        if by_name || !internal.is_own(address) {
            return Ok(address);
        }
        refused = DenyReason::OwnAddress;
    }
    Err(refused)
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
    /// One of the operator's own public addresses, under a rule that does
    /// not name the host.
    OwnAddress,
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
            DenyReason::OwnAddress => "own_address",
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
        /// Whether the rule names this host exactly, and not by a wildcard
        /// or `any_public_host`.
        by_name: bool,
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
            ConnectTarget::Http { host, port } => self.admit_name(
                &normalise(host),
                *port,
                &[Protocol::Http],
                TlsMode::Passthrough,
            ),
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

    /// The first rule that admits `name` on `port` by one of `protocols`,
    /// the rules that name one host before those that name many: what an
    /// author or an operator says of a host by its name decides for it, so a
    /// host some rule names on `port` is admitted by no wider rule there. A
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
        let named = self.egress.iter().filter(|rule| names_one_host(rule));
        let wider = self.egress.iter().filter(|rule| !names_one_host(rule));
        let mut decided_by_name = false;
        for rule in named.chain(wider) {
            if decided_by_name && !names_one_host(rule) {
                break;
            }
            if !rule.ports.contains(&port) {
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
            let protocol_fits = match rule.protocol {
                None => rule.target == EgressTarget::AnyPublicHost,
                Some(_) if rule.tls == TlsMode::Terminate => stream == TlsMode::Terminate,
                Some(p) => protocols.contains(&p),
            };
            if !protocol_fits {
                decided_by_name |= names_one_host(rule);
                continue;
            }
            return Decision::Allow {
                rule: rule.to_string(),
                host: destination,
                port,
                protocol: rule.protocol,
                tls: rule.tls,
                by_name: names_one_host(rule),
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
                by_name: true,
            };
        }
        deny(None, port, DenyReason::NotInPolicy)
    }
}

fn names_one_host(rule: &EgressRule) -> bool {
    matches!(
        rule.target,
        EgressTarget::Host(HostPattern::Exact(_) | HostPattern::Address(_))
    )
}

fn deny(host: Option<String>, port: u16, reason: DenyReason) -> Decision {
    Decision::Deny { host, port, reason }
}

fn normalise(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}
