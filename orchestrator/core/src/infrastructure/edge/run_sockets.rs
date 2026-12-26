// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The sockets of a run on its edge host, carried by whichever stream the
//! run has now (ADR-117, Update of 2026-12-23, item 4; DEC-117 clause 11;
//! zaru ITEM-907).
//!
//! A run outlives its stream: one that drops may be back within the run's
//! reconnect time. The sidecar and its sockets stay as they are meanwhile,
//! and a connection a container makes with no stream there is closed at once,
//! so nothing gets out and nothing waits.

use super::run_network_mux::{Mux, Opened, Socket};
use crate::infrastructure::network_layer::forwarder::Listen;
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

/// How long to wait after a connection could not be taken, as when this
/// process has no file descriptor left.
const ACCEPT_AGAIN_AFTER: Duration = Duration::from_millis(100);

/// The daemon's end of a run directory's sockets.
pub struct RunSockets {
    conn: UnixListener,
    /// The sidecar's own socket.
    dial: PathBuf,
    control: tokio::sync::Mutex<Control>,
    carrier: Mutex<Option<Arc<Mux>>>,
}

struct Control {
    sidecar: UnixStream,
    /// What the sidecar was asked to listen on. Asked twice, it would fail
    /// to bind and exit.
    asked: BTreeSet<Listen>,
}

impl RunSockets {
    /// `control` is the sidecar's connection to the control socket, `conn`
    /// the socket it opens its connections to, `dial` its own.
    pub fn new(control: UnixStream, conn: UnixListener, dial: PathBuf) -> Self {
        Self {
            conn,
            dial,
            control: tokio::sync::Mutex::new(Control {
                sidecar: control,
                asked: BTreeSet::new(),
            }),
            carrier: Mutex::new(None),
        }
    }

    /// Carry the run's connections over `mux` from now on. An earlier stream
    /// is over, and so are the connections on it.
    pub fn attach(&self, mux: Arc<Mux>) {
        if let Some(earlier) = self.carrier.lock().replace(mux) {
            earlier.close();
        }
    }

    /// `mux`'s stream is over. A newer one, attached meanwhile, stays.
    pub fn detach(&self, mux: &Arc<Mux>) {
        mux.close();
        let mut carrier = self.carrier.lock();
        if carrier.as_ref().is_some_and(|now| Arc::ptr_eq(now, mux)) {
            *carrier = None;
        }
    }

    /// Take the sidecar's connections for as long as this is awaited.
    pub async fn serve(&self) {
        loop {
            let stream = match self.conn.accept().await {
                Ok((stream, _)) => stream,
                Err(e) => {
                    warn!(error = %e, "a run's connection could not be taken");
                    tokio::time::sleep(ACCEPT_AGAIN_AFTER).await;
                    continue;
                }
            };
            let Some(mux) = self.carrier.lock().clone() else {
                continue;
            };
            // Not waited for: a full stream holds up this one alone. What
            // the mux does not take is closed here, as the stream is dropped.
            tokio::spawn(async move {
                let _ = mux.open(Socket::Conn, stream).await;
            });
        }
    }

    /// Connect what the orchestrator opened on `mux`: the network layer's
    /// connections to services of the run, and nothing else.
    pub async fn connect(&self, mux: &Mux, opened: Opened) {
        if opened.socket != Socket::Dial {
            return mux.refuse(opened).await;
        }
        match UnixStream::connect(&self.dial).await {
            Ok(stream) => mux.accept(opened, stream),
            Err(e) => {
                warn!(error = %e, "a run's sidecar takes no connection");
                mux.refuse(opened).await;
            }
        }
    }

    /// Have the sidecar listen on `ports`, the whole list each time.
    pub async fn listen(&self, ports: impl IntoIterator<Item = Listen>) -> io::Result<()> {
        let mut control = self.control.lock().await;
        for port in ports {
            if control.asked.contains(&port) {
                continue;
            }
            control.sidecar.write_all(port.line().as_bytes()).await?;
            control.asked.insert(port);
        }
        Ok(())
    }
}
