// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::domain::client_address::parse_trusted_proxies;
use aegis_orchestrator_core::domain::node_config::HttpConnectionLimits;
use axum::extract::ConnectInfo;
use axum::routing::get;
use axum::Router;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::{serve, Connections};

/// Enough for a slow machine.
const SOON: Duration = Duration::from_secs(10);

async fn node(limits: HttpConnectionLimits, trusted: &[&str]) -> SocketAddr {
    async fn peer(ConnectInfo(peer): ConnectInfo<SocketAddr>) -> String {
        peer.ip().to_string()
    }
    let trusted: Vec<String> = trusted.iter().map(|entry| entry.to_string()).collect();
    let trusted = parse_trusted_proxies(&trusted).unwrap();
    let connections = Connections::new(limits, Arc::new(trusted));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/", get(peer));
    tokio::spawn(serve(listener, app, connections, std::future::pending()));
    addr
}

/// An answered connection that stays open, or `None` when the node closes it.
async fn connection(addr: SocketAddr) -> Option<TcpStream> {
    let mut stream = TcpStream::connect(addr).await.ok()?;
    let request = b"GET / HTTP/1.1\r\nHost: node\r\n\r\n";
    stream.write_all(request).await.ok()?;
    let mut answer = [0_u8; 1024];
    let read = timeout(SOON, stream.read(&mut answer)).await.unwrap();
    let read = read.ok().filter(|read| *read > 0)?;
    let answer = String::from_utf8_lossy(&answer[..read]);
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    Some(stream)
}

#[tokio::test]
async fn a_request_whose_headers_do_not_end_is_closed() {
    let limits = HttpConnectionLimits {
        headers_within_secs: 1,
        ..HttpConnectionLimits::default()
    };
    let addr = node(limits, &[]).await;
    for sent in ["", "GET / HTTP/1.1\r\nHost: node\r\n"] {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(sent.as_bytes()).await.unwrap();
        let mut rest = Vec::new();
        let ended = timeout(SOON, stream.read_to_end(&mut rest)).await;
        assert!(ended.is_ok(), "still open after {sent:?}");
    }
}

/// Headers are kept until they are complete, so a connection keeps only so
/// much of them.
#[tokio::test]
async fn headers_longer_than_64_kib_are_answered_431() {
    let addr = node(HttpConnectionLimits::default(), &[]).await;
    let mut unfinished = b"GET / HTTP/1.1\r\nHost: node\r\nX-Long: ".to_vec();
    unfinished.resize(64 * 1024, b'a');
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(&unfinished).await.unwrap();
    let mut answer = Vec::new();
    let ended = timeout(SOON, stream.read_to_end(&mut answer)).await;
    ended.expect("it waits for the rest").unwrap();
    let answer = String::from_utf8_lossy(&answer);
    assert!(answer.starts_with("HTTP/1.1 431"), "{answer}");

    let request = reqwest::Client::new().get(format!("http://{addr}/"));
    let request = request.header("X-Long", "a".repeat(40_000));
    assert_eq!(request.send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn one_address_holds_only_so_many_connections() {
    let limits = HttpConnectionLimits {
        per_address: 2,
        ..HttpConnectionLimits::default()
    };
    let addr = node(limits, &[]).await;
    let first = connection(addr).await.expect("the first");
    let _second = connection(addr).await.expect("the second");
    assert!(connection(addr).await.is_none(), "a third was served");

    drop(first);
    let again = async {
        while connection(addr).await.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(SOON, again)
        .await
        .expect("no room after one closed");
}

#[test]
fn the_addresses_of_one_ipv6_network_share_their_connections() {
    let limits = HttpConnectionLimits {
        per_address: 1,
        ..HttpConnectionLimits::default()
    };
    let connections = Connections::new(limits, Arc::default());
    let first = connections.admit("2001:db8:1:2::1".parse().unwrap());
    assert!(first.is_ok());
    let same_network = connections.admit("2001:db8:1:2::2".parse().unwrap());
    assert!(same_network.is_err());
    let another = connections.admit("2001:db8:1:3::1".parse().unwrap());
    assert!(another.is_ok());
}

/// Everybody's requests come through our own proxy.
#[tokio::test]
async fn our_own_proxy_holds_as_many_as_it_needs() {
    let limits = HttpConnectionLimits {
        per_address: 1,
        ..HttpConnectionLimits::default()
    };
    let addr = node(limits, &["127.0.0.1/32"]).await;
    let mut open = Vec::new();
    for _ in 0..3 {
        open.push(connection(addr).await.expect("one more"));
    }
}

#[tokio::test]
async fn a_request_carries_its_peer() {
    let addr = node(HttpConnectionLimits::default(), &[]).await;
    let answer = reqwest::get(format!("http://{addr}/")).await.unwrap();
    assert_eq!(answer.text().await.unwrap(), "127.0.0.1");
}
