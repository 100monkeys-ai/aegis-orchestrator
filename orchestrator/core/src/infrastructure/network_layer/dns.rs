// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The run's DNS messages (AEGIS ADR-169 D7): one question read, one
//! answer written. The network layer is the run's only resolver, so this is
//! all of DNS a run container ever sees.

use std::net::Ipv4Addr;

/// `A`.
pub const TYPE_A: u16 = 1;
/// `AAAA`.
pub const TYPE_AAAA: u16 = 28;

const RCODE_NOERROR: u8 = 0;
const RCODE_FORMERR: u8 = 1;
const RCODE_NXDOMAIN: u8 = 3;
const RCODE_NOTIMP: u8 = 4;

/// The answers' time to live: short, so a policy change at the next run
/// is not held back by a cache.
const TTL_SECONDS: u32 = 30;

/// A query's one question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub id: u16,
    pub flags: u16,
    /// Lower case, without the trailing dot.
    pub name: String,
    pub qtype: u16,
    pub qclass: u16,
    /// The question section's bytes, echoed in the answer.
    raw: Vec<u8>,
}

/// Read a query. `None` for a message that is not a query of one question.
pub fn parse_query(message: &[u8]) -> Option<Question> {
    if message.len() < 12 {
        return None;
    }
    let id = u16::from_be_bytes([message[0], message[1]]);
    let flags = u16::from_be_bytes([message[2], message[3]]);
    let qdcount = u16::from_be_bytes([message[4], message[5]]);
    if flags & 0x8000 != 0 || qdcount != 1 {
        return None;
    }
    let mut at = 12;
    let mut labels: Vec<String> = Vec::new();
    loop {
        let len = *message.get(at)? as usize;
        at += 1;
        if len == 0 {
            break;
        }
        // A query's name is never compressed.
        if len & 0xc0 != 0 || len > 63 {
            return None;
        }
        let label = message.get(at..at + len)?;
        labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
        at += len;
        if at > 12 + 255 {
            return None;
        }
    }
    let qtype = u16::from_be_bytes([*message.get(at)?, *message.get(at + 1)?]);
    let qclass = u16::from_be_bytes([*message.get(at + 2)?, *message.get(at + 3)?]);
    at += 4;
    Some(Question {
        id,
        flags,
        name: labels.join("."),
        qtype,
        qclass,
        raw: message[12..at].to_vec(),
    })
}

impl Question {
    fn header(&self, rcode: u8, answers: u16) -> Vec<u8> {
        let opcode = self.flags & 0x7800;
        let rd = self.flags & 0x0100;
        // QR, AA and RA set; the opcode and RD echoed.
        let flags: u16 = 0x8000 | opcode | 0x0400 | rd | 0x0080 | rcode as u16;
        let mut out = Vec::with_capacity(12 + self.raw.len() + 16);
        out.extend_from_slice(&self.id.to_be_bytes());
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&answers.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes());
        out.extend_from_slice(&self.raw);
        out
    }

    /// `name` is `address` (an `A` query), or exists with no record of the
    /// type asked for (any other type: no `AAAA`, no `HTTPS`, so no ECH
    /// configuration reaches the client).
    pub fn answer(&self, address: Ipv4Addr) -> Vec<u8> {
        if self.qtype != TYPE_A || self.qclass != 1 {
            return self.header(RCODE_NOERROR, 0);
        }
        let mut out = self.header(RCODE_NOERROR, 1);
        out.extend_from_slice(&[0xc0, 0x0c]);
        out.extend_from_slice(&TYPE_A.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&TTL_SECONDS.to_be_bytes());
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&address.octets());
        out
    }

    /// `name` does not exist.
    pub fn nxdomain(&self) -> Vec<u8> {
        self.header(RCODE_NXDOMAIN, 0)
    }

    /// A query other than a standard one.
    pub fn not_implemented(&self) -> Vec<u8> {
        self.header(RCODE_NOTIMP, 0)
    }
}

/// The answer to a message that could not be read, where it has an id.
pub fn format_error(message: &[u8]) -> Option<Vec<u8>> {
    if message.len() < 2 {
        return None;
    }
    let mut out = vec![message[0], message[1]];
    out.extend_from_slice(&(0x8000u16 | RCODE_FORMERR as u16).to_be_bytes());
    out.extend_from_slice(&[0; 8]);
    Some(out)
}

/// A query for `name` of `qtype`, as a resolver sends it.
pub fn query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&[0; 6]);
    for label in name.trim_end_matches('.').split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out
}

/// An answer's response code and its `A` addresses.
pub fn read_answer(message: &[u8]) -> Option<(u8, Vec<Ipv4Addr>)> {
    let question = {
        let mut copy = message.to_vec();
        if copy.len() < 4 {
            return None;
        }
        copy[2] &= 0x7f;
        parse_query(&copy)?
    };
    let rcode = message[3] & 0x0f;
    let ancount = u16::from_be_bytes([message[6], message[7]]);
    let mut at = 12 + question.raw.len();
    let mut addresses = Vec::new();
    for _ in 0..ancount {
        // A pointer name (two bytes), type, class, ttl, rdlength.
        at += 2;
        let rtype = u16::from_be_bytes([*message.get(at)?, *message.get(at + 1)?]);
        let rdlen = u16::from_be_bytes([*message.get(at + 8)?, *message.get(at + 9)?]) as usize;
        at += 10;
        let rdata = message.get(at..at + rdlen)?;
        if rtype == TYPE_A && rdlen == 4 {
            addresses.push(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]));
        }
        at += rdlen;
    }
    Some((rcode, addresses))
}
