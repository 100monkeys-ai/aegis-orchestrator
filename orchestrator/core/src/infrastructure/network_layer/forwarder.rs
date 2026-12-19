// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis nal-forward`: the network layer's sidecar on a host-process node
//! (AEGIS ADR-169 D8, Amended 2026-12-19).
//!
//! The sidecar runs the orchestrator's own image on the run's networks and
//! nowhere else: it has no route off the host and no uplink. It listens on
//! the ports the core asks for and forwards every connection, and every DNS
//! datagram, to the core over the Unix sockets in its run directory, each
//! opened with a PROXY v2 header naming the container that connected
//! ([`super::proxy_protocol`]). The core decides, dials and audits; the
//! sidecar only carries bytes.
//!
//! The run directory holds two sockets the core listens on, and one the
//! sidecar does:
//!
//! - `control`: the sidecar connects once and reads lines, `tcp <port>` or
//!   `udp <port>`, each a port to start listening on. When the core closes
//!   it, the run is over and the sidecar exits.
//! - `conn`: one connection per forwarded connection or datagram.
//! - `dial`, the sidecar's: the core opens one connection per connection to
//!   a peer on the run's service network, which the host cannot reach,
//!   with a PROXY v2 header naming the peer as its destination. The sidecar
//!   dials it and splices. It listens before it connects to `control`.

use super::proxy_protocol::{ProxyHeader, Transport};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UdpSocket, UnixListener, UnixStream};
use tracing::{debug, warn};

/// The name of the control socket in a run directory.
pub const CONTROL_SOCKET: &str = "control";
/// The name of the connection socket in a run directory.
pub const CONN_SOCKET: &str = "conn";
/// The name of the sidecar's own socket, for the core's dials to peers.
pub const DIAL_SOCKET: &str = "dial";
/// Where the run directory is mounted in the sidecar.
pub const SIDECAR_RUN_DIR: &str = "/run/aegis-nal";

/// A port the core asks the sidecar to listen on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Listen {
    Tcp(u16),
    Udp(u16),
}

impl Listen {
    /// The control line that asks for this port.
    pub fn line(&self) -> String {
        match self {
            Listen::Tcp(port) => format!("tcp {port}\n"),
            Listen::Udp(port) => format!("udp {port}\n"),
        }
    }

    pub fn parse(line: &str) -> Option<Listen> {
        let (kind, port) = line.trim().split_once(' ')?;
        let port: u16 = port.trim().parse().ok()?;
        match kind {
            "tcp" => Some(Listen::Tcp(port)),
            "udp" => Some(Listen::Udp(port)),
            _ => None,
        }
    }
}

/// Run the forwarder for the run directory `run_dir` until the core closes
/// its control socket.
pub async fn run(run_dir: &Path) -> io::Result<()> {
    let conn = Arc::new(run_dir.join(CONN_SOCKET));
    let dial_path = run_dir.join(DIAL_SOCKET);
    let _ = std::fs::remove_file(&dial_path);
    let dial = UnixListener::bind(&dial_path)?;
    // Only the core, as the orchestrator's user, may dial through it.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dial_path, std::fs::Permissions::from_mode(0o600))?;
    }
    let dialing = tokio::spawn(serve_dials(dial));
    let result = serve_control(run_dir, conn).await;
    dialing.abort();
    let _ = std::fs::remove_file(&dial_path);
    result
}

async fn serve_control(run_dir: &Path, conn: Arc<PathBuf>) -> io::Result<()> {
    let control = UnixStream::connect(run_dir.join(CONTROL_SOCKET)).await?;
    let mut lines = BufReader::new(control).lines();
    while let Some(line) = lines.next_line().await? {
        let Some(listen) = Listen::parse(&line) else {
            warn!(line = %line, "nal-forward: an unreadable control line");
            continue;
        };
        let conn = conn.clone();
        match listen {
            Listen::Tcp(port) => {
                let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await?;
                tokio::spawn(forward_tcp(listener, conn));
            }
            Listen::Udp(port) => {
                let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).await?;
                tokio::spawn(forward_udp(Arc::new(socket), conn));
            }
        }
        debug!(?listen, "nal-forward: listening");
    }
    Ok(())
}

/// The core's dials to peers: each connection's header names the peer.
async fn serve_dials(listener: UnixListener) {
    loop {
        let Ok((mut core, _)) = listener.accept().await else {
            return;
        };
        tokio::spawn(async move {
            let Ok(header) = super::proxy_protocol::read_header(&mut core).await else {
                return;
            };
            if header.transport != Transport::Stream {
                return;
            }
            let Ok(mut peer) = tokio::net::TcpStream::connect(header.destination).await else {
                return;
            };
            let _ = tokio::io::copy_bidirectional(&mut core, &mut peer).await;
        });
    }
}

/// Open a connection to `peer` through the sidecar's `dial` socket.
pub async fn dial_through(dial_socket: &Path, peer: SocketAddr) -> io::Result<UnixStream> {
    let mut stream = UnixStream::connect(dial_socket).await?;
    let header = ProxyHeader {
        transport: Transport::Stream,
        source: SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        destination: peer,
    };
    stream.write_all(&header.encode()).await?;
    Ok(stream)
}

async fn forward_tcp(listener: TcpListener, conn: Arc<PathBuf>) {
    loop {
        let Ok((mut stream, source)) = listener.accept().await else {
            return;
        };
        let conn = conn.clone();
        tokio::spawn(async move {
            let Ok(destination) = stream.local_addr() else {
                return;
            };
            let Ok(mut core) = UnixStream::connect(conn.as_path()).await else {
                return;
            };
            let header = ProxyHeader {
                transport: Transport::Stream,
                source,
                destination,
            };
            if core.write_all(&header.encode()).await.is_err() {
                return;
            }
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut core).await;
        });
    }
}

async fn forward_udp(socket: Arc<UdpSocket>, conn: Arc<PathBuf>) {
    let Ok(local) = socket.local_addr() else {
        return;
    };
    let mut buf = vec![0u8; 4096];
    loop {
        let Ok((n, source)) = socket.recv_from(&mut buf).await else {
            return;
        };
        let message = buf[..n].to_vec();
        let socket = socket.clone();
        let conn = conn.clone();
        tokio::spawn(async move {
            if let Ok(answer) = exchange_datagram(&conn, source, local, &message).await {
                let _ = socket.send_to(&answer, source).await;
            }
        });
    }
}

/// Carry one datagram to the core and read its answer.
pub async fn exchange_datagram(
    conn: &Path,
    source: SocketAddr,
    destination: SocketAddr,
    message: &[u8],
) -> io::Result<Vec<u8>> {
    let mut core = UnixStream::connect(conn).await?;
    let header = ProxyHeader {
        transport: Transport::Datagram,
        source,
        destination,
    };
    let mut out = header.encode();
    out.extend_from_slice(&(message.len() as u16).to_be_bytes());
    out.extend_from_slice(message);
    core.write_all(&out).await?;
    let mut len = [0u8; 2];
    core.read_exact(&mut len).await?;
    let mut answer = vec![0u8; u16::from_be_bytes(len) as usize];
    core.read_exact(&mut answer).await?;
    Ok(answer)
}
