// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The PROXY protocol, version 2, as the network layer's forwarder speaks it
//! (AEGIS ADR-169 D8, Amended 2026-12-19).
//!
//! On a host-process node a sidecar, `aegis nal-forward`, joins the run's
//! networks and forwards each connection it accepts to the in-process core
//! over a Unix socket: one socket connection per forwarded connection,
//! opened with a v2 header carrying the container's source and the address
//! and port it connected to, then a splice. A DNS datagram is carried the
//! same way, as a header for UDP followed by the message in DNS-over-TCP
//! framing, and answered in that framing. The wire is this small on
//! purpose, so a forwarder and a core of nearby versions stay compatible.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use tokio::io::{AsyncRead, AsyncReadExt};

/// The v2 signature every header starts with.
pub const SIGNATURE: [u8; 12] = [
    0x0d, 0x0a, 0x0d, 0x0a, 0x00, 0x0d, 0x0a, 0x51, 0x55, 0x49, 0x54, 0x0a,
];

/// Which transport the forwarded connection arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Stream,
    Datagram,
}

/// What a header says of the connection it opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProxyHeader {
    pub transport: Transport,
    /// The container's address and port.
    pub source: SocketAddr,
    /// The network layer's address and the port the container connected to.
    pub destination: SocketAddr,
}

impl ProxyHeader {
    /// The header's bytes: v2, command PROXY.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = SIGNATURE.to_vec();
        out.push(0x21);
        let transport = match self.transport {
            Transport::Stream => 0x1,
            Transport::Datagram => 0x2,
        };
        match (self.source.ip(), self.destination.ip()) {
            (IpAddr::V4(s), IpAddr::V4(d)) => {
                out.push(0x10 | transport);
                out.extend_from_slice(&12u16.to_be_bytes());
                out.extend_from_slice(&s.octets());
                out.extend_from_slice(&d.octets());
            }
            (s, d) => {
                out.push(0x20 | transport);
                out.extend_from_slice(&36u16.to_be_bytes());
                out.extend_from_slice(&v6(s).octets());
                out.extend_from_slice(&v6(d).octets());
            }
        }
        out.extend_from_slice(&self.source.port().to_be_bytes());
        out.extend_from_slice(&self.destination.port().to_be_bytes());
        out
    }
}

fn v6(address: IpAddr) -> Ipv6Addr {
    match address {
        IpAddr::V4(v4) => v4.to_ipv6_mapped(),
        IpAddr::V6(v6) => v6,
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("PROXY v2: {what}"))
}

/// Read one header from the start of `stream`. Anything but a v2 PROXY
/// header for TCP or UDP over IPv4 or IPv6 is refused: the core never
/// guesses which container a connection is.
pub async fn read_header<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<ProxyHeader> {
    let mut fixed = [0u8; 16];
    stream.read_exact(&mut fixed).await?;
    if fixed[..12] != SIGNATURE {
        return Err(invalid("no signature"));
    }
    if fixed[12] != 0x21 {
        return Err(invalid("not version 2 with command PROXY"));
    }
    let family = fixed[13] >> 4;
    let transport = match fixed[13] & 0x0f {
        0x1 => Transport::Stream,
        0x2 => Transport::Datagram,
        _ => return Err(invalid("not TCP or UDP")),
    };
    let len = u16::from_be_bytes([fixed[14], fixed[15]]) as usize;
    if len > 512 {
        return Err(invalid("address block too long"));
    }
    let mut block = vec![0u8; len];
    stream.read_exact(&mut block).await?;
    let (source, destination, ports_at) = match family {
        0x1 if len >= 12 => {
            let s = Ipv4Addr::new(block[0], block[1], block[2], block[3]);
            let d = Ipv4Addr::new(block[4], block[5], block[6], block[7]);
            (IpAddr::V4(s), IpAddr::V4(d), 8)
        }
        0x2 if len >= 36 => {
            let s: [u8; 16] = block[..16].try_into().expect("16 bytes");
            let d: [u8; 16] = block[16..32].try_into().expect("16 bytes");
            let s = Ipv6Addr::from(s);
            let d = Ipv6Addr::from(d);
            let s = s.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(s));
            let d = d.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(d));
            (s, d, 32)
        }
        _ => return Err(invalid("not IPv4 or IPv6")),
    };
    let sport = u16::from_be_bytes([block[ports_at], block[ports_at + 1]]);
    let dport = u16::from_be_bytes([block[ports_at + 2], block[ports_at + 3]]);
    Ok(ProxyHeader {
        transport,
        source: SocketAddr::new(source, sport),
        destination: SocketAddr::new(destination, dport),
    })
}
