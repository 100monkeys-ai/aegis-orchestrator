// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The connection to the Temporal server (`temporal_connection`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use tokio::net::{TcpListener, TcpStream};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic_health::pb::{health_client::HealthClient, HealthCheckRequest};

use super::cluster::cluster_tls::choose_tls_provider;
use super::platform_tls::ca::{FileCaKey, PlatformCa};
use super::platform_tls::{platform_san, PlatformService};
use super::temporal_connection::TemporalConnection;
use crate::domain::node_config::{TemporalConfig, TemporalTlsConfig};

const HOUR: Duration = Duration::from_secs(3_600);

struct World {
    dir: tempfile::TempDir,
    platform: Arc<PlatformCa>,
    servers: CertifiedIssuer<'static, KeyPair>,
}

impl World {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let platform = platform_ca(dir.path().join("platform-ca.key")).await;
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let servers = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();
        std::fs::write(dir.path().join("servers.pem"), servers.pem()).unwrap();
        Self {
            dir,
            platform,
            servers,
        }
    }

    /// A server named `name` that asks its callers for a platform
    /// certificate: `host:port`.
    async fn server(&self, name: &str) -> String {
        choose_tls_provider();
        let key = KeyPair::generate().unwrap();
        let certificate = CertificateParams::new(vec![name.to_string()])
            .unwrap()
            .signed_by(&key, &self.servers)
            .unwrap();
        let tls = ServerTlsConfig::new()
            .identity(Identity::from_pem(certificate.pem(), key.serialize_pem()))
            .client_ca_root(Certificate::from_pem(self.platform.trust_bundle_pem()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (_reporter, health) = tonic_health::server::health_reporter();
        let router = Server::builder()
            .tls_config(tls)
            .unwrap()
            .add_service(health);
        tokio::spawn(router.serve_with_incoming(TcpListenerStream::new(listener)));
        address
    }

    fn servers_file(&self) -> PathBuf {
        self.dir.path().join("servers.pem")
    }

    fn tls(&self, server_name: Option<&str>) -> TemporalTlsConfig {
        TemporalTlsConfig {
            ca_cert: self.servers_file().display().to_string(),
            server_name: server_name.map(str::to_string),
        }
    }

    fn connection(&self, address: &str, server_name: Option<&str>) -> TemporalConnection {
        let tls = self.tls(server_name);
        TemporalConnection::configured(address, Some(&tls), Some(self.platform.clone())).unwrap()
    }
}

async fn platform_ca(key: PathBuf) -> Arc<PlatformCa> {
    let key = FileCaKey::open_or_create(&key).unwrap();
    Arc::new(PlatformCa::new(Arc::new(key)).await.unwrap())
}

/// One call to the server over `connection`, at `now`.
async fn call(connection: &TemporalConnection, now: SystemTime) -> anyhow::Result<()> {
    HealthClient::new(connection.channel_at(now).await?)
        .check(HealthCheckRequest {
            service: String::new(),
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_server_that_asks_for_a_platform_certificate_is_shown_cores_own() {
    let world = World::new().await;
    let address = world.server("127.0.0.1").await;
    let now = SystemTime::now();
    let connection = world.connection(&address, None);
    call(&connection, now).await.unwrap();
    let shown = connection.presents().await.unwrap();
    assert_eq!(
        platform_san(&shown),
        Some(PlatformService::Orchestrator.san())
    );

    let plain = TemporalConnection::plaintext(&address).unwrap();
    assert!(call(&plain, now).await.is_err(), "no certificate");

    let stranger = platform_ca(world.dir.path().join("another.key")).await;
    let tls = world.tls(None);
    let other = TemporalConnection::configured(&address, Some(&tls), Some(stranger)).unwrap();
    assert!(call(&other, now).await.is_err(), "another CA's certificate");
}

#[tokio::test]
async fn only_the_server_the_configuration_names_is_spoken_to() {
    let world = World::new().await;
    let address = world.server("frontend.temporal").await;
    let now = SystemTime::now();
    let named = world.connection(&address, Some("frontend.temporal"));
    call(&named, now).await.unwrap();
    assert!(call(&world.connection(&address, None), now).await.is_err());

    // The platform's CA signs no Temporal server.
    std::fs::write(world.servers_file(), world.platform.trust_bundle_pem()).unwrap();
    let misled = world.connection(&address, Some("frontend.temporal"));
    assert!(call(&misled, now).await.is_err());
}

/// A certificate lives 24 hours and is replaced at half of them.
#[tokio::test]
async fn a_new_certificate_opens_a_new_connection() {
    let world = World::new().await;
    let address = world.server("127.0.0.1").await;
    let connection = world.connection(&address, None);
    let now = SystemTime::now();
    call(&connection, now - 13 * HOUR).await.unwrap();
    let first = connection.presents().await.unwrap();
    call(&connection, now - 2 * HOUR).await.unwrap();
    assert_eq!(connection.presents().await.unwrap(), first, "still young");

    call(&connection, now).await.unwrap();
    assert_ne!(connection.presents().await.unwrap(), first);
}

/// The open connection stays while a new one cannot be made, and that is
/// tried again.
#[tokio::test]
async fn a_renewal_that_fails_keeps_the_open_connection_and_is_tried_again() {
    let world = World::new().await;
    let address = world.server("127.0.0.1").await;
    let connection = world.connection(&address, None);
    let now = SystemTime::now();
    call(&connection, now - 13 * HOUR).await.unwrap();
    let first = connection.presents().await.unwrap();

    let away = world.dir.path().join("away.pem");
    std::fs::rename(world.servers_file(), &away).unwrap();
    call(&connection, now - Duration::from_secs(120))
        .await
        .unwrap();
    assert_eq!(connection.presents().await.unwrap(), first);

    std::fs::rename(&away, world.servers_file()).unwrap();
    call(&connection, now).await.unwrap();
    assert_ne!(connection.presents().await.unwrap(), first);
}

/// Stands before `server`: the first connection reaches it, any later one is
/// accepted and never answered.
async fn answers_once(server: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        tokio::spawn(async move {
            let mut onward = TcpStream::connect(server).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut first, &mut onward).await;
        });
        let mut silent = Vec::new();
        while let Ok((held, _)) = listener.accept().await {
            silent.push(held);
        }
    });
    address
}

/// Every call to Temporal waits while a connection is opened, so that ends by
/// itself, and the open one is used on.
#[tokio::test]
async fn an_address_that_does_not_answer_holds_up_the_calls_ten_seconds() {
    let world = World::new().await;
    let address = answers_once(world.server("127.0.0.1").await).await;
    let connection = world.connection(&address, None);
    let now = SystemTime::now();
    call(&connection, now - 13 * HOUR).await.unwrap();
    let first = connection.presents().await.unwrap();

    tokio::time::pause();
    let began = tokio::time::Instant::now();
    connection.channel_at(now).await.unwrap();
    assert_eq!(connection.presents().await.unwrap(), first);
    assert_eq!(began.elapsed().as_secs(), 10);

    // The minute until the next try begins when this one has ended.
    let soon = now + Duration::from_secs(65);
    connection.channel_at(soon).await.unwrap();
    assert_eq!(began.elapsed().as_secs(), 10);

    let unopened = world.connection(&address, None);
    assert!(unopened.channel_at(now).await.is_err());
}

#[tokio::test]
async fn with_the_setting_no_call_is_made_in_the_clear() {
    let world = World::new().await;
    let tls = world.tls(None);
    let ca = Some(world.platform.clone());
    let plain = TemporalConnection::configured("http://t:7243", Some(&tls), ca.clone());
    assert!(plain.is_err(), "a plaintext address");
    let no_ca = TemporalConnection::configured("t:7243", Some(&tls), None);
    let reason = no_ca.err().unwrap().to_string();
    assert!(reason.contains("spec.temporal.tls"), "{reason}");
    let secured = TemporalConnection::configured("t:7243", Some(&tls), ca).unwrap();
    assert_eq!(secured.uri(), "https://t:7243");
}

#[test]
fn without_the_setting_the_address_is_dialled_as_before() {
    let config: TemporalConfig = serde_json::from_str("{}").unwrap();
    assert!(config.tls.is_none());
    for (address, uri) in [
        ("temporal:7233", "http://temporal:7233"),
        ("http://temporal:7233", "http://temporal:7233"),
    ] {
        let connection = TemporalConnection::configured(address, None, None).unwrap();
        assert_eq!(connection.uri(), uri);
    }
}
