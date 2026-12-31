// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The connection to the SeaweedFS filer's gRPC (`filer_grpc`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic_health::pb::{health_client::HealthClient, HealthCheckRequest};

use super::filer_grpc::{FilerChannel, FilerGrpc, LOOK_AGAIN};
use crate::domain::node_config::FilerGrpcTlsConfig;
use crate::infrastructure::cluster::cluster_tls::choose_tls_provider;

type Ca = CertifiedIssuer<'static, KeyPair>;

fn ca() -> Ca {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
}

/// A certificate for `name` signed by `ca`, and its key, PEM.
fn leaf(ca: &Ca, name: &str) -> (String, String) {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(vec![name.to_string()]).unwrap();
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let certificate = params.signed_by(&key, ca).unwrap();
    (certificate.pem(), key.serialize_pem())
}

/// A server that asks its callers for a certificate of `ca`: `host:port`.
async fn server(ca: &Ca, name: &str) -> String {
    choose_tls_provider();
    let (certificate, key) = leaf(ca, name);
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(certificate, key))
        .client_ca_root(Certificate::from_pem(ca.pem()));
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

struct Files(tempfile::TempDir);

impl Files {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn at(&self, name: &str) -> PathBuf {
        Path::new(self.0.path()).join(name)
    }

    /// A client certificate of `signer`, and `trust` as the CA to trust.
    fn write(&self, signer: &Ca, trust: &Ca) -> String {
        let (certificate, key) = leaf(signer, "orchestrator");
        std::fs::write(self.at("cert"), &certificate).unwrap();
        std::fs::write(self.at("key"), key).unwrap();
        std::fs::write(self.at("ca"), trust.pem()).unwrap();
        certificate
    }

    fn config(&self, server_name: Option<&str>) -> FilerGrpcTlsConfig {
        let path = |name: &str| self.at(name).display().to_string();
        FilerGrpcTlsConfig {
            cert_path: path("cert"),
            key_path: path("key"),
            ca_cert: path("ca"),
            server_name: server_name.map(str::to_string),
        }
    }
}

/// One call to the server over `channel`, at `now`.
async fn call(channel: &FilerChannel, now: Instant) -> Result<(), String> {
    let open = channel.get(now).await.map_err(|e| e.to_string())?;
    HealthClient::new(open)
        .check(HealthCheckRequest {
            service: String::new(),
        })
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tokio::test]
async fn only_a_caller_with_a_certificate_of_the_file_store_gets_through() {
    let (own, other) = (ca(), ca());
    let address = server(&own, "127.0.0.1").await;
    let now = Instant::now();
    let with = |files: &Files| {
        FilerChannel::new(FilerGrpc::at(address.as_str()).with_tls(files.config(None)))
    };

    let files = Files::new();
    files.write(&own, &own);
    call(&with(&files), now).await.expect("its own certificate");

    files.write(&other, &own);
    assert!(call(&with(&files), now).await.is_err(), "another CA's");

    files.write(&own, &other);
    assert!(
        call(&with(&files), now).await.is_err(),
        "a server the caller does not trust"
    );

    let plain = FilerChannel::new(FilerGrpc::at(address.as_str()));
    assert!(call(&plain, now).await.is_err(), "no certificate");
}

/// The filer's certificate may carry another name than the host it is
/// reached at.
#[tokio::test]
async fn the_servers_name_is_the_configured_one() {
    let own = ca();
    let address = server(&own, "filer.storage").await;
    let files = Files::new();
    files.write(&own, &own);
    let named = |name| {
        FilerChannel::new(FilerGrpc::at(address.as_str()).with_tls(files.config(name)))
    };
    let now = Instant::now();
    call(&named(Some("filer.storage")), now).await.unwrap();
    assert!(call(&named(None), now).await.is_err());
    assert!(call(&named(Some("other.storage")), now).await.is_err());
}

#[tokio::test]
async fn a_renewed_certificate_is_used_without_a_restart() {
    let own = ca();
    let address = server(&own, "127.0.0.1").await;
    let files = Files::new();
    let first = files.write(&own, &own);
    let channel = FilerChannel::new(FilerGrpc::at(address).with_tls(files.config(None)));
    let start = Instant::now();
    call(&channel, start).await.unwrap();
    assert_eq!(channel.presents().await.as_deref(), Some(first.as_bytes()));

    let second = files.write(&own, &own);
    call(&channel, start + LOOK_AGAIN + Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(channel.presents().await.as_deref(), Some(second.as_bytes()));
}

/// Files caught half written, or gone, leave the open connection as it is.
#[tokio::test]
async fn a_certificate_that_cannot_be_used_keeps_the_open_connection() {
    let own = ca();
    let address = server(&own, "127.0.0.1").await;
    let files = Files::new();
    let first = files.write(&own, &own);
    let channel = FilerChannel::new(FilerGrpc::at(address).with_tls(files.config(None)));
    let mut now = Instant::now();
    call(&channel, now).await.unwrap();

    std::fs::write(files.at("cert"), "half a certif").unwrap();
    now += LOOK_AGAIN + Duration::from_secs(1);
    call(&channel, now).await.unwrap();
    std::fs::rename(files.at("key"), files.at("elsewhere")).unwrap();
    now += LOOK_AGAIN + Duration::from_secs(1);
    call(&channel, now).await.unwrap();
    assert_eq!(channel.presents().await.as_deref(), Some(first.as_bytes()));
}

/// Without its files a connection is refused, never made in the clear.
#[tokio::test]
async fn without_its_files_no_connection_is_made() {
    let files = Files::new();
    let grpc = FilerGrpc::at("127.0.0.1:1").with_tls(files.config(None));
    assert_eq!(grpc.uri(), "https://127.0.0.1:1");
    let refused = FilerChannel::new(grpc).get(Instant::now()).await;
    let reason = refused.unwrap_err().to_string();
    assert!(reason.contains("certificate"), "{reason}");
}

#[test]
fn without_the_setting_the_connection_is_as_before() {
    assert_eq!(FilerGrpc::at("filer:18888").uri(), "http://filer:18888");
}
