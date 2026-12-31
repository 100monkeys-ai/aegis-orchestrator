// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The connections the daemon's HTTP server holds open
//! (`spec.http_connections`).
//!
//! A connection that sends no complete headers in time is closed, between two
//! requests as before the first, and one address holds only so many at once.
//! Our own proxy, through which everybody comes, is not counted.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::domain::client_address::{counted_as, Cidr};
use aegis_orchestrator_core::domain::node_config::HttpConnectionLimits;
use axum::extract::ConnectInfo;
use axum::serve::Listener;
use axum::Router;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::{service_fn, Service};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use parking_lot::Mutex;
use tokio::net::TcpListener;

/// The most a request's headers may have, and what a connection keeps of
/// them until they are complete. Longer ones are answered 431.
const HEADERS_AT_MOST: usize = 64 * 1024;

/// How many connections each address holds.
pub(crate) struct Connections {
    limits: HttpConnectionLimits,
    /// Our own proxies, which are not counted.
    trusted: Arc<Vec<Cidr>>,
    open: Mutex<HashMap<IpAddr, usize>>,
}

/// A counted connection, until it is dropped.
struct Open {
    connections: Arc<Connections>,
    peer: IpAddr,
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut open = self.connections.open.lock();
        if let Some(of_one) = open.get_mut(&self.peer) {
            *of_one -= 1;
            if *of_one == 0 {
                open.remove(&self.peer);
            }
        }
    }
}

impl Connections {
    pub(crate) fn new(limits: HttpConnectionLimits, trusted: Arc<Vec<Cidr>>) -> Arc<Self> {
        Arc::new(Self {
            limits,
            trusted,
            open: Mutex::default(),
        })
    }

    /// Whether `peer` may open one more, and what counts it.
    fn admit(self: &Arc<Self>, peer: IpAddr) -> Result<Option<Open>, ()> {
        if self.trusted.iter().any(|proxy| proxy.contains(peer)) {
            return Ok(None);
        }
        let peer = counted_as(peer);
        let mut open = self.open.lock();
        let of_one = open.entry(peer).or_default();
        if *of_one >= self.limits.per_address {
            return Err(());
        }
        *of_one += 1;
        if *of_one == self.limits.per_address {
            // Once, not for each one closed.
            tracing::warn!(%peer, "this address holds all the connections it may; more are closed");
        }
        Ok(Some(Open {
            connections: self.clone(),
            peer,
        }))
    }
}

/// Serve `app` on `listener` until `stopping`, then until each open
/// connection has had its answer. Each request carries its socket peer
/// (`ConnectInfo`).
pub(crate) async fn serve(
    mut listener: TcpListener,
    app: Router,
    connections: Arc<Connections>,
    stopping: impl Future<Output = ()>,
) {
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .max_buf_size(HEADERS_AT_MOST)
        .header_read_timeout(Duration::from_secs(connections.limits.headers_within_secs));
    let app = TowerToHyperService::new(app);
    let answering = GracefulShutdown::new();
    tokio::pin!(stopping);
    loop {
        let (stream, peer): (_, SocketAddr) = tokio::select! {
            accepted = Listener::accept(&mut listener) => accepted,
            () = &mut stopping => break,
        };
        let Ok(open) = connections.admit(peer.ip()) else {
            continue;
        };
        let app = app.clone();
        let service = service_fn(move |mut request: hyper::Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(peer));
            app.call(request)
        });
        let connection = answering.watch(http.serve_connection(TokioIo::new(stream), service));
        tokio::spawn(async move {
            let _open = open;
            if let Err(error) = connection.await {
                tracing::debug!(%peer, %error, "a connection ended early");
            }
        });
    }
    drop(listener);
    answering.shutdown().await;
}

#[cfg(test)]
#[path = "connections_tests.rs"]
mod tests;
