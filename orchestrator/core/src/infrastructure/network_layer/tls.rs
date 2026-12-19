// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The TLS ClientHello as the SNI router reads it (AEGIS ADR-169 D3): its
//! server name and whether it offers Encrypted ClientHello. Nothing past the
//! ClientHello is read; the stream is passed through.

use tokio::io::{AsyncRead, AsyncReadExt};

/// The content type of a TLS handshake record.
pub const HANDSHAKE: u8 = 0x16;
const CLIENT_HELLO: u8 = 0x01;
const EXT_SERVER_NAME: u16 = 0x0000;
const EXT_ENCRYPTED_CLIENT_HELLO: u16 = 0xfe0d;
/// The most of a ClientHello the router reads before it decides.
const MAX_CLIENT_HELLO: usize = 64 * 1024;

/// What the router learnt from a ClientHello.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClientHello {
    pub sni: Option<String>,
    pub ech: bool,
}

/// Why a stream was not a ClientHello.
#[derive(Debug, thiserror::Error)]
pub enum ClientHelloError {
    #[error("the stream is not TLS")]
    NotTls,
    #[error("the ClientHello is malformed")]
    Malformed,
    #[error("the ClientHello is larger than {MAX_CLIENT_HELLO} bytes")]
    TooLarge,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Read records from `stream` until its ClientHello is whole. Answers the
/// ClientHello and every byte read, which the router replays upstream.
/// `first` holds bytes already read from the stream.
pub async fn read_client_hello<S: AsyncRead + Unpin>(
    stream: &mut S,
    first: Vec<u8>,
) -> Result<(ClientHello, Vec<u8>), ClientHelloError> {
    let mut read = first;
    let mut handshake: Vec<u8> = Vec::new();
    let mut at = 0;
    loop {
        while read.len() < at + 5 {
            fill(stream, &mut read).await?;
        }
        let header = &read[at..at + 5];
        if header[0] != HANDSHAKE {
            return Err(ClientHelloError::NotTls);
        }
        let len = u16::from_be_bytes([header[3], header[4]]) as usize;
        while read.len() < at + 5 + len {
            fill(stream, &mut read).await?;
        }
        handshake.extend_from_slice(&read[at + 5..at + 5 + len]);
        at += 5 + len;
        if handshake.len() >= 4 {
            if handshake[0] != CLIENT_HELLO {
                return Err(ClientHelloError::Malformed);
            }
            let body = u32::from_be_bytes([0, handshake[1], handshake[2], handshake[3]]) as usize;
            if body > MAX_CLIENT_HELLO {
                return Err(ClientHelloError::TooLarge);
            }
            if handshake.len() >= 4 + body {
                let hello = parse_client_hello(&handshake[4..4 + body])
                    .ok_or(ClientHelloError::Malformed)?;
                return Ok((hello, read));
            }
        }
        if read.len() > MAX_CLIENT_HELLO + 5 * 16 {
            return Err(ClientHelloError::TooLarge);
        }
    }
}

async fn fill<S: AsyncRead + Unpin>(
    stream: &mut S,
    read: &mut Vec<u8>,
) -> Result<(), ClientHelloError> {
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).await?;
    if n == 0 {
        return Err(ClientHelloError::Malformed);
    }
    read.extend_from_slice(&buf[..n]);
    if read.len() > MAX_CLIENT_HELLO + 1024 {
        return Err(ClientHelloError::TooLarge);
    }
    Ok(())
}

/// The server name and ECH offer of a ClientHello's body.
pub fn parse_client_hello(body: &[u8]) -> Option<ClientHello> {
    let mut at = 2 + 32; // legacy_version, random
    let session = *body.get(at)? as usize;
    at += 1 + session;
    let suites = u16::from_be_bytes([*body.get(at)?, *body.get(at + 1)?]) as usize;
    at += 2 + suites;
    let compression = *body.get(at)? as usize;
    at += 1 + compression;
    let mut hello = ClientHello::default();
    if at == body.len() {
        return Some(hello);
    }
    let extensions_len = u16::from_be_bytes([*body.get(at)?, *body.get(at + 1)?]) as usize;
    at += 2;
    let end = at + extensions_len;
    if end > body.len() {
        return None;
    }
    while at + 4 <= end {
        let kind = u16::from_be_bytes([body[at], body[at + 1]]);
        let len = u16::from_be_bytes([body[at + 2], body[at + 3]]) as usize;
        at += 4;
        let data = body.get(at..at + len)?;
        at += len;
        match kind {
            EXT_SERVER_NAME => hello.sni = parse_server_name(data),
            EXT_ENCRYPTED_CLIENT_HELLO => hello.ech = true,
            _ => {}
        }
    }
    Some(hello)
}

fn parse_server_name(data: &[u8]) -> Option<String> {
    let list = u16::from_be_bytes([*data.first()?, *data.get(1)?]) as usize;
    let mut at = 2;
    let end = (2 + list).min(data.len());
    while at + 3 <= end {
        let kind = data[at];
        let len = u16::from_be_bytes([data[at + 1], data[at + 2]]) as usize;
        at += 3;
        let name = data.get(at..at + len)?;
        at += len;
        if kind == 0 {
            return std::str::from_utf8(name)
                .ok()
                .map(|n| n.trim_end_matches('.').to_ascii_lowercase());
        }
    }
    None
}

/// A minimal ClientHello record naming `sni`, and offering ECH when `ech`:
/// what a client sends first, for tests of the router.
pub fn client_hello_record(sni: Option<&str>, ech: bool) -> Vec<u8> {
    let mut extensions = Vec::new();
    if let Some(name) = sni {
        let mut entry = vec![0u8];
        entry.extend_from_slice(&(name.len() as u16).to_be_bytes());
        entry.extend_from_slice(name.as_bytes());
        let mut list = (entry.len() as u16).to_be_bytes().to_vec();
        list.extend_from_slice(&entry);
        extensions.extend_from_slice(&EXT_SERVER_NAME.to_be_bytes());
        extensions.extend_from_slice(&(list.len() as u16).to_be_bytes());
        extensions.extend_from_slice(&list);
    }
    if ech {
        extensions.extend_from_slice(&EXT_ENCRYPTED_CLIENT_HELLO.to_be_bytes());
        extensions.extend_from_slice(&4u16.to_be_bytes());
        extensions.extend_from_slice(&[0, 0, 0, 0]);
    }
    let mut body = vec![0x03, 0x03];
    body.extend_from_slice(&[7u8; 32]);
    body.push(0);
    body.extend_from_slice(&2u16.to_be_bytes());
    body.extend_from_slice(&[0x13, 0x01]);
    body.extend_from_slice(&[1, 0]);
    body.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
    body.extend_from_slice(&extensions);
    let mut handshake = vec![CLIENT_HELLO];
    handshake.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    handshake.extend_from_slice(&body);
    let mut record = vec![HANDSHAKE, 0x03, 0x01];
    record.extend_from_slice(&(handshake.len() as u16).to_be_bytes());
    record.extend_from_slice(&handshake);
    record
}
