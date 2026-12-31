// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The client address core can trust (AEGIS ADR-164 W10)
//!
//! A per-address limit keys only on an address core can trust:
//!
//! - the address the edge sets, `CF-Connecting-IP`, believed only when the
//!   request's socket peer is a configured trusted proxy
//!   (`spec.workload_identity.trusted_proxies`);
//! - otherwise the socket peer itself.
//!
//! `X-Forwarded-For` is never read: any client can send one.

use std::net::{IpAddr, Ipv6Addr};
use std::str::FromStr;

/// One CIDR block, e.g. `10.0.0.0/8` or `fd00::/8`. A bare address is a
/// block of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    network: IpAddr,
    prefix: u8,
}

impl Cidr {
    /// Whether `ip` is inside this block. An IPv4-mapped IPv6 address is
    /// compared as its IPv4 address.
    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = canonical(ip);
        match (self.network, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = mask_u32(self.prefix);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = mask_u128(self.prefix);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

fn mask_u32(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

fn mask_u128(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    }
}

/// An IPv4-mapped IPv6 address as its IPv4 address; any other unchanged.
pub fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// What a limit for one address counts `ip` as: an IPv4 address itself, an
/// IPv6 address its /64 network. One connection to the internet has a whole
/// /64, so its single addresses would each have a limit of their own.
pub fn counted_as(ip: IpAddr) -> IpAddr {
    match canonical(ip) {
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0).into()
        }
        v4 => v4,
    }
}

impl FromStr for Cidr {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let network: IpAddr = addr
            .trim()
            .parse()
            .map_err(|_| format!("{s:?} is not an address or a CIDR block"))?;
        let max = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(p) => p
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= max)
                .ok_or_else(|| format!("{s:?} has a prefix length outside 0 to {max}"))?,
        };
        Ok(Self { network, prefix })
    }
}

/// Parse every entry of `spec.workload_identity.trusted_proxies`.
pub fn parse_trusted_proxies(entries: &[String]) -> Result<Vec<Cidr>, String> {
    entries
        .iter()
        .map(|e| {
            e.parse::<Cidr>()
                .map_err(|why| format!("trusted_proxies: {why}"))
        })
        .collect()
}

/// The client address of a request whose socket peer is `peer` and which
/// carried `cf_connecting_ip` (the `CF-Connecting-IP` header, if any).
///
/// The header is believed only when `peer` is inside `trusted` and the
/// header is one well-formed address; otherwise the answer is `peer`.
pub fn trusted_client_address(
    peer: IpAddr,
    cf_connecting_ip: Option<&str>,
    trusted: &[Cidr],
) -> IpAddr {
    let peer = canonical(peer);
    if !trusted.iter().any(|c| c.contains(peer)) {
        return peer;
    }
    cf_connecting_ip
        .and_then(|h| h.trim().parse::<IpAddr>().ok())
        .map(canonical)
        .unwrap_or(peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_ranges() -> Vec<Cidr> {
        parse_trusted_proxies(&[
            "10.0.0.0/8".into(),
            "172.16.0.0/12".into(),
            "192.168.0.0/16".into(),
        ])
        .unwrap()
    }

    #[test]
    fn cidr_blocks_parse_and_contain() {
        let c: Cidr = "172.16.0.0/12".parse().unwrap();
        assert!(c.contains("172.31.255.1".parse().unwrap()));
        assert!(!c.contains("172.32.0.1".parse().unwrap()));
        assert!(c.contains("::ffff:172.16.0.9".parse().unwrap()));
        let one: Cidr = "203.0.113.7".parse().unwrap();
        assert!(one.contains("203.0.113.7".parse().unwrap()));
        assert!(!one.contains("203.0.113.8".parse().unwrap()));
        let v6: Cidr = "fd00::/8".parse().unwrap();
        assert!(v6.contains("fd12::1".parse().unwrap()));
        for bad in ["10.0.0.0/33", "fd00::/129", "not-an-address", "10.0.0.0/x"] {
            assert!(bad.parse::<Cidr>().is_err(), "{bad} parsed");
        }
    }

    #[test]
    fn a_public_peer_is_keyed_on_itself_not_on_the_header_it_sends() {
        let peer: IpAddr = "198.51.100.20".parse().unwrap();
        assert_eq!(
            trusted_client_address(peer, Some("203.0.113.9"), &private_ranges()),
            peer
        );
    }

    #[test]
    fn a_trusted_peer_is_keyed_on_the_edges_header() {
        let peer: IpAddr = "10.89.0.15".parse().unwrap();
        assert_eq!(
            trusted_client_address(peer, Some("203.0.113.9"), &private_ranges()),
            "203.0.113.9".parse::<IpAddr>().unwrap()
        );
        // A trusted peer without the header, or with a malformed one, is
        // keyed on itself.
        assert_eq!(trusted_client_address(peer, None, &private_ranges()), peer);
        assert_eq!(
            trusted_client_address(peer, Some("203.0.113.9, 10.0.0.1"), &private_ranges()),
            peer
        );
    }

    #[test]
    fn an_ipv6_address_counts_with_its_network() {
        let counted = |address: &str| counted_as(address.parse().unwrap()).to_string();
        assert_eq!(counted("2001:db8:1:2:3:4:5:6"), "2001:db8:1:2::");
        assert_eq!(counted("2001:db8:1:2::9"), "2001:db8:1:2::");
        assert_eq!(counted("2001:db8:1:3::9"), "2001:db8:1:3::");
        assert_eq!(counted("203.0.113.9"), "203.0.113.9");
        assert_eq!(counted("::ffff:203.0.113.9"), "203.0.113.9");
    }

    #[test]
    fn with_no_trusted_proxy_every_request_is_keyed_on_its_peer() {
        let peer: IpAddr = "10.89.0.15".parse().unwrap();
        assert_eq!(trusted_client_address(peer, Some("203.0.113.9"), &[]), peer);
    }
}
