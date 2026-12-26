// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The sidecar's place in a run directory on the orchestrator, for a run
//! whose sidecar is on an edge host (ADR-117, Update of 2026-12-23, item 4;
//! DEC-117 clause 11; zaru ITEM-907).
//!
//! The network layer speaks to a sidecar through three sockets
//! ([`crate::infrastructure::network_layer::forwarder`]). This holds the
//! sidecar's end of them and carries what passes over whichever stream the
//! run's host has open, so the network layer decides, dials and records as it
//! does for a run on its own node. With no stream, nothing is connected.

use super::run_network_mux::{Mux, Opened, Socket};
use crate::infrastructure::network_layer::forwarder::{
    Listen, CONN_SOCKET, CONTROL_SOCKET, DIAL_SOCKET,
};
use parking_lot::Mutex;
use std::collections::BTreeSet;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::warn;

/// How long to wait after a connection could not be taken.
const ACCEPT_AGAIN_AFTER: Duration = Duration::from_millis(100);

type Carrier = Arc<Mutex<Option<Arc<Mux>>>>;

/// The sidecar's end of one run directory. Dropping it leaves the directory.
pub struct StandIn {
    conn: PathBuf,
    /// Every port the network layer has asked for.
    listens: watch::Receiver<BTreeSet<Listen>>,
    carrier: Carrier,
    tasks: [JoinHandle<()>; 2],
}

impl StandIn {
    /// Take the sidecar's place in `run_dir`, where the network layer is
    /// listening. As the sidecar does, it listens before it connects.
    pub async fn start(run_dir: &Path) -> io::Result<Self> {
        let dial_path = run_dir.join(DIAL_SOCKET);
        let dial = UnixListener::bind(&dial_path)?;
        std::fs::set_permissions(&dial_path, std::fs::Permissions::from_mode(0o600))?;
        let control = UnixStream::connect(run_dir.join(CONTROL_SOCKET)).await?;
        let (tell, listens) = watch::channel(BTreeSet::new());
        let carrier = Carrier::default();
        Ok(Self {
            conn: run_dir.join(CONN_SOCKET),
            listens,
            tasks: [
                tokio::spawn(read_listens(control, tell)),
                tokio::spawn(carry_dials(dial, carrier.clone())),
            ],
            carrier,
        })
    }

    pub fn listens(&self) -> watch::Receiver<BTreeSet<Listen>> {
        self.listens.clone()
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

    /// Connect what the host opened on `mux`: a container's connection, to
    /// this run's network layer, and nothing else.
    pub async fn connect(&self, mux: &Mux, opened: Opened) {
        if opened.socket != Socket::Conn {
            return mux.refuse(opened).await;
        }
        match UnixStream::connect(&self.conn).await {
            Ok(stream) => mux.accept(opened, stream),
            Err(e) => {
                warn!(error = %e, "the network layer takes no connection of an edge run");
                mux.refuse(opened).await;
            }
        }
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        if let Some(mux) = self.carrier.lock().take() {
            mux.close();
        }
    }
}

async fn read_listens(control: UnixStream, tell: watch::Sender<BTreeSet<Listen>>) {
    let mut lines = BufReader::new(control).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        match Listen::parse(&line) {
            Some(listen) => tell.send_if_modified(|asked| asked.insert(listen)),
            None => {
                warn!(line = %line, "an unreadable control line for an edge run");
                continue;
            }
        };
    }
}

async fn carry_dials(dial: UnixListener, carrier: Carrier) {
    loop {
        let stream = match dial.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                warn!(error = %e, "a connection to a service of an edge run could not be taken");
                tokio::time::sleep(ACCEPT_AGAIN_AFTER).await;
                continue;
            }
        };
        let Some(mux) = carrier.lock().clone() else {
            continue;
        };
        tokio::spawn(async move {
            let _ = mux.open(Socket::Dial, stream).await;
        });
    }
}
