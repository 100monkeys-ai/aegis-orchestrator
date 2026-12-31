// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-171 (Update of 2026-12-19): CLAUSE-979, the CA, its 24-hour
//! certificates and their renewal without a restart; CLAUSE-980, the
//! platform listener's refusals, each logged with its SAN.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use base64::Engine;
use rcgen::{KeyPair, SigningKey, PKCS_ECDSA_P256_SHA256};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::TlsConnector;
use tonic::transport::{Endpoint, Server};
use tonic_health::pb::health_client::HealthClient;
use tonic_health::pb::HealthCheckRequest;

use super::ca::{CaError, CaKey, FileCaKey, PlatformCa, TransitCaKey, TransitSigning, TRANSIT_KEY};
use super::listener::{client_config, incoming};
use super::{authorize, authorize_certificate, uri_sans, PlatformRpc, PlatformService};
use super::{ServerIdentity, SAN_PREFIX};

const T0: u64 = 1_800_000_000;

fn at(seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
}

fn file_key(dir: &tempfile::TempDir) -> Arc<dyn CaKey> {
    Arc::new(FileCaKey::open_or_create(&dir.path().join("platform-ca.key")).unwrap())
}

async fn file_ca(dir: &tempfile::TempDir) -> Arc<PlatformCa> {
    Arc::new(PlatformCa::new(file_key(dir)).await.unwrap())
}

/// Transit, as OpenBao answers it, over a P-256 key held here.
struct RingTransit {
    pair: KeyPair,
    version: u64,
    reachable: bool,
}

#[async_trait]
impl TransitSigning for RingTransit {
    async fn transit_public_key(&self, key: &str) -> Result<(u64, String), String> {
        if !self.reachable {
            return Err("connection refused".to_string());
        }
        assert_eq!(key, TRANSIT_KEY);
        Ok((self.version, self.pair.public_key_pem()))
    }

    async fn transit_sign_version(
        &self,
        key: &str,
        version: u64,
        data: &[u8],
    ) -> Result<String, String> {
        assert_eq!((key, version), (TRANSIT_KEY, self.version));
        let signature = SigningKey::sign(&self.pair, data).unwrap();
        Ok(format!(
            "vault:v{version}:{}",
            base64::engine::general_purpose::STANDARD.encode(signature)
        ))
    }
}

/// Whether `leaf` chains to `root` at `now`, as a platform client checks.
fn verifies_under(root: &[u8], leaf: &[u8], now: SystemTime) -> Result<(), String> {
    use tokio_rustls::rustls::RootCertStore;
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(root.to_vec()))
        .map_err(|e| e.to_string())?;
    let leaf = CertificateDer::from(leaf.to_vec());
    let parsed = tokio_rustls::rustls::server::ParsedCertificate::try_from(&leaf)
        .map_err(|e| e.to_string())?;
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    tokio_rustls::rustls::client::verify_server_cert_signed_by_trust_anchor(
        &parsed,
        &roots,
        &[],
        UnixTime::since_unix_epoch(now.duration_since(SystemTime::UNIX_EPOCH).unwrap()),
        provider.signature_verification_algorithms.all,
    )
    .map_err(|e| e.to_string())
}

fn validity_seconds(der: &[u8]) -> (i64, i64) {
    let (_, parsed) = x509_parser::parse_x509_certificate(der).unwrap();
    (
        parsed.validity().not_before.timestamp(),
        parsed.validity().not_after.timestamp(),
    )
}

#[tokio::test]
async fn a_service_certificate_names_only_its_service_and_lives_24_hours() {
    let dir = tempfile::tempdir().unwrap();
    let ca = file_ca(&dir).await;
    let pair = ca
        .issue_with_new_key(PlatformService::TemporalWorker, at(T0))
        .await
        .unwrap();
    let der = &pair.certificate.der;
    assert_eq!(
        uri_sans(der),
        vec!["spiffe://aegis/platform/temporal-worker".to_string()]
    );
    assert_eq!(validity_seconds(der), (T0 as i64, T0 as i64 + 24 * 3600));
    assert_eq!(pair.certificate.renew_at(), at(T0 + 12 * 3600));
    verifies_under(ca.root_der(), der, at(T0 + 60)).unwrap();
    assert!(
        verifies_under(ca.root_der(), der, at(T0 + 24 * 3600 + 1)).is_err(),
        "a certificate older than 24 hours must not verify"
    );
}

#[tokio::test]
async fn a_csr_names_nothing_and_a_forged_csr_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let ca = file_ca(&dir).await;
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut asked =
        rcgen::CertificateParams::new(vec!["orchestrator.example".to_string()]).unwrap();
    asked.subject_alt_names.push(rcgen::SanType::URI(
        format!("{SAN_PREFIX}orchestrator").try_into().unwrap(),
    ));
    let csr = asked.serialize_request(&key).unwrap();
    let issued = ca
        .issue_for_csr(PlatformService::TemporalWorker, csr.der(), at(T0))
        .await
        .unwrap();
    assert_eq!(
        uri_sans(&issued.der),
        vec![PlatformService::TemporalWorker.san()],
        "the certificate names the service it is issued for, never what the CSR asks"
    );

    let mut forged = csr.der().to_vec();
    let last = forged.len() - 1;
    forged[last] ^= 0x01;
    let refused = ca
        .issue_for_csr(PlatformService::TemporalWorker, &forged, at(T0))
        .await
        .unwrap_err();
    assert!(matches!(refused, CaError::Request(_)), "{refused}");
}

#[tokio::test]
async fn the_transit_key_signs_certificates_that_verify_under_its_root() {
    let transit = Arc::new(RingTransit {
        pair: KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap(),
        version: 3,
        reachable: true,
    });
    let key = TransitCaKey::connect(transit).await.unwrap();
    let ca = PlatformCa::new(Arc::new(key)).await.unwrap();
    let pair = ca
        .issue_with_new_key(PlatformService::TemporalWorker, at(T0))
        .await
        .unwrap();
    verifies_under(ca.root_der(), &pair.certificate.der, at(T0 + 60)).unwrap();
}

#[tokio::test]
async fn an_unreachable_transit_key_is_an_error_that_says_why() {
    let transit = Arc::new(RingTransit {
        pair: KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap(),
        version: 1,
        reachable: false,
    });
    let Err(error) = TransitCaKey::connect(transit).await else {
        panic!("an unreachable Transit key must not give a CA key");
    };
    assert_eq!(
        error.to_string(),
        "the platform CA's key: Transit key platform-ca could not be read: connection refused"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn the_key_file_is_made_once_with_mode_0600_and_a_readable_one_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data").join("platform-ca.key");
    let first = FileCaKey::open_or_create(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let again = FileCaKey::open_or_create(&path).unwrap();
    assert_eq!(
        first.public_point(),
        again.public_point(),
        "a restart keeps the key"
    );

    let first_root = PlatformCa::new(Arc::new(first)).await.unwrap();
    let pair = first_root
        .issue_with_new_key(PlatformService::TemporalWorker, at(T0))
        .await
        .unwrap();
    let restarted = PlatformCa::new(Arc::new(again)).await.unwrap();
    verifies_under(restarted.root_der(), &pair.certificate.der, at(T0 + 60))
        .expect("a certificate issued before a restart verifies under the rebuilt root");

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let Err(refused) = FileCaKey::open_or_create(&path) else {
        panic!("a CA key others can read must be refused");
    };
    assert!(refused.to_string().contains("must be 0600"), "{refused}");
}

/// The host's FUSE daemon is named as a platform client before anything uses
/// the name, so a configuration that names it is taken (zaru ITEM-1462).
#[test]
fn the_fuse_daemon_is_a_platform_client_that_calls_no_execution_events() {
    let fuse = PlatformService::client_named("fuse-daemon").expect("a platform client");
    assert_eq!(fuse.san(), "spiffe://aegis/platform/fuse-daemon");
    assert_eq!(PlatformService::from_san(&fuse.san()), Some(fuse));
    assert!(!PlatformRpc::ExecutionEvents.callers().contains(&fuse));
}

#[test]
fn the_table_admits_the_worker_to_execution_events_and_no_one_else() {
    assert_eq!(
        PlatformRpc::ExecutionEvents.callers(),
        &[PlatformService::TemporalWorker]
    );
    assert_eq!(
        PlatformService::from_san("spiffe://aegis/platform/temporal-worker"),
        Some(PlatformService::TemporalWorker)
    );
    assert_eq!(
        PlatformService::from_san("spiffe://aegis/platform/nope"),
        None
    );
    assert_eq!(
        PlatformService::from_san("spiffe://other/platform/temporal-worker"),
        None
    );
    assert_eq!(
        authorize_certificate(PlatformRpc::ExecutionEvents, None)
            .unwrap_err()
            .to_string(),
        "ExecutionEvents refused: the caller presented no platform certificate"
    );
}

/// The log lines written while `f` runs, on this thread.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn install(&self) -> tracing::subscriber::DefaultGuard {
        let writer = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .finish(),
        )
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// A platform listener serving gRPC health behind `ExecutionEvents`'
/// authorisation; answers its address and the server's task.
async fn serve(identity: &ServerIdentity) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (_reporter, health) = tonic_health::server::health_reporter();
    let guarded = tonic::service::interceptor::InterceptedService::new(
        health,
        |request: tonic::Request<()>| {
            authorize(PlatformRpc::ExecutionEvents, &request).map(|_| request)
        },
    );
    let stream = incoming(listener, identity.server_config().unwrap());
    let task = tokio::spawn(async move {
        Server::builder()
            .add_service(guarded)
            .serve_with_incoming(stream)
            .await
            .unwrap();
    });
    (address, task)
}

/// A TLS handshake with the listener; answers the server's certificate.
async fn handshake(
    address: &str,
    root: &[u8],
    identity: Option<(&[u8], &str)>,
) -> Result<Vec<u8>, String> {
    let config = client_config(root, PlatformService::Orchestrator, identity).unwrap();
    let tcp = TcpStream::connect(address)
        .await
        .map_err(|e| e.to_string())?;
    let tls = TlsConnector::from(config)
        .connect(ServerName::try_from("platform").unwrap(), tcp)
        .await
        .map_err(|e| e.to_string())?;
    Ok(tls.get_ref().1.peer_certificates().unwrap()[0]
        .as_ref()
        .to_vec())
}

/// A health check on the listener, as a caller presenting `identity`.
async fn call(
    address: &str,
    root: &[u8],
    identity: Option<(&[u8], &str)>,
) -> Result<(), tonic::Status> {
    let config = client_config(root, PlatformService::Orchestrator, identity).unwrap();
    let address = address.to_string();
    let connector = tower::service_fn(move |_uri: tonic::transport::Uri| {
        let config = config.clone();
        let address = address.clone();
        async move {
            let tcp = TcpStream::connect(address).await?;
            let tls = TlsConnector::from(config)
                .connect(ServerName::try_from("platform").unwrap(), tcp)
                .await?;
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tls))
        }
    });
    let channel = Endpoint::from_static("http://platform")
        .connect_with_connector(connector)
        .await
        .map_err(|e| tonic::Status::unavailable(format!("{e:?}")))?;
    HealthClient::new(channel)
        .check(HealthCheckRequest {
            service: String::new(),
        })
        .await
        .map(|_| ())
}

/// CLAUSE-979: renewal at half-life, with the clock passed past it,
/// changes the certificate the running listener presents.
#[tokio::test(flavor = "current_thread")]
async fn renewal_at_half_life_swaps_the_listener_certificate_without_a_restart() {
    // Issued 13 hours ago, so that half-life is an hour past and both
    // certificates verify by the clock the client's handshake reads.
    let t0 = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 13 * 3600;
    let dir = tempfile::tempdir().unwrap();
    let ca = file_ca(&dir).await;
    let identity = ServerIdentity::issue(ca.clone(), at(t0)).await.unwrap();
    let (address, server) = serve(&identity).await;

    let before = handshake(&address, ca.root_der(), None).await.unwrap();
    assert_eq!(validity_seconds(&before).0, t0 as i64);

    assert!(!identity.renew_if_due(at(t0 + 12 * 3600 - 1)).await.unwrap());
    assert_eq!(
        handshake(&address, ca.root_der(), None).await.unwrap(),
        before
    );

    assert!(identity.renew_if_due(at(t0 + 12 * 3600)).await.unwrap());
    let after = handshake(&address, ca.root_der(), None).await.unwrap();
    assert_ne!(after, before);
    assert_eq!(validity_seconds(&after).0, (t0 + 12 * 3600) as i64);
    assert_eq!(uri_sans(&after), vec![PlatformService::Orchestrator.san()]);
    assert!(
        !server.is_finished(),
        "the listener served on through the renewal"
    );
    server.abort();
}

/// CLAUSE-980: `ExecutionEvents` takes the worker's certificate, and
/// refuses no certificate, a cluster-CA certificate and a platform
/// certificate with another SAN, each refusal logged with its SAN.
#[tokio::test(flavor = "current_thread")]
async fn execution_events_takes_the_worker_and_refuses_every_other_caller() {
    let logs = Captured::default();
    let _guard = logs.install();
    let dir = tempfile::tempdir().unwrap();
    let ca = file_ca(&dir).await;
    let identity = ServerIdentity::issue(ca.clone(), SystemTime::now())
        .await
        .unwrap();
    let (address, server) = serve(&identity).await;
    let now = SystemTime::now();

    let worker = ca
        .issue_with_new_key(PlatformService::TemporalWorker, now)
        .await
        .unwrap();
    call(
        &address,
        ca.root_der(),
        Some((&worker.certificate.der, &worker.key_pem)),
    )
    .await
    .expect("the worker's certificate is admitted");

    let none = call(&address, ca.root_der(), None).await.unwrap_err();
    assert_eq!(none.code(), tonic::Code::PermissionDenied);
    assert_eq!(
        none.message(),
        "ExecutionEvents refused: the caller presented no platform certificate"
    );

    let other = ca
        .issue_with_new_key(PlatformService::Orchestrator, now)
        .await
        .unwrap();
    let refused = call(
        &address,
        ca.root_der(),
        Some((&other.certificate.der, &other.key_pem)),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::PermissionDenied);
    assert_eq!(
        refused.message(),
        "ExecutionEvents refused: SAN spiffe://aegis/platform/orchestrator may not call it"
    );

    // A cluster CA's certificate, naming the worker: refused at the handshake.
    let cluster_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut cluster_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    cluster_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let cluster_ca = rcgen::CertifiedIssuer::self_signed(cluster_params, cluster_key).unwrap();
    let node_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut node_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    node_params.subject_alt_names = vec![rcgen::SanType::URI(
        PlatformService::TemporalWorker.san().try_into().unwrap(),
    )];
    node_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    let node = node_params.signed_by(&node_key, &cluster_ca).unwrap();
    let cluster = call(
        &address,
        ca.root_der(),
        Some((node.der().as_ref(), &node_key.serialize_pem())),
    )
    .await;
    assert!(cluster.is_err(), "a cluster-CA certificate must be refused");

    let logged = logs.text();
    assert!(
        logged.contains("ExecutionEvents refused: the caller presented no platform certificate")
            && (logged.contains("san=\"none\"") || logged.contains("san=none")),
        "{logged}"
    );
    assert!(
        logged.contains("SAN spiffe://aegis/platform/orchestrator may not call it"),
        "{logged}"
    );
    assert!(
        logged.contains("refused a client certificate")
            && logged.contains("spiffe://aegis/platform/temporal-worker"),
        "{logged}"
    );
    server.abort();
}

/// The CA's key in a real OpenBao: the Transit key `platform-ca`
/// (`ecdsa-p256`), reached through `OpenBaoSecretStore` under exactly the
/// policy the deployment grants (ADR-171 Update U6): update on
/// `transit/sign/platform-ca`, read on `transit/keys/platform-ca`. Runs
/// against an OpenBao dev server named by `AEGIS_TEST_OPENBAO_URL` and its
/// root token `AEGIS_TEST_OPENBAO_ROOT_TOKEN`, which it uses only to set
/// the server up; without them it does nothing and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_transit_key_in_openbao_signs_under_the_deployment_policy() {
    use crate::domain::node_config::{
        SecretBackendAppRoleConfig, SecretBackendConfig, SecretBackendTlsConfig,
    };
    use crate::domain::secrets::SensitiveUrl;
    use crate::infrastructure::secrets_manager::OpenBaoSecretStore;
    let (Ok(url), Ok(root)) = (
        std::env::var("AEGIS_TEST_OPENBAO_URL"),
        std::env::var("AEGIS_TEST_OPENBAO_ROOT_TOKEN"),
    ) else {
        eprintln!("AEGIS_TEST_OPENBAO_URL is not set: the OpenBao Transit test does nothing");
        return;
    };
    let http = reqwest::Client::new();
    let bao = |method: reqwest::Method, path: &str, body: serde_json::Value| {
        http.request(method, format!("{url}/v1/{path}"))
            .header("X-Vault-Token", &root)
            .json(&body)
            .send()
    };
    let post = reqwest::Method::POST;
    let _ = bao(
        post.clone(),
        "sys/mounts/transit",
        serde_json::json!({"type": "transit"}),
    )
    .await;
    let _ = bao(
        post.clone(),
        "sys/auth/approle",
        serde_json::json!({"type": "approle"}),
    )
    .await;
    bao(
        post.clone(),
        &format!("transit/keys/{TRANSIT_KEY}"),
        serde_json::json!({"type": "ecdsa-p256", "exportable": false}),
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    let policy = format!(
        "path \"transit/sign/{TRANSIT_KEY}\" {{ capabilities = [\"update\"] }}\n\
         path \"transit/keys/{TRANSIT_KEY}\" {{ capabilities = [\"read\"] }}\n"
    );
    bao(
        reqwest::Method::PUT,
        "sys/policies/acl/platform-ca-test",
        serde_json::json!({ "policy": policy }),
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    bao(
        post.clone(),
        "auth/approle/role/platform-ca-test",
        serde_json::json!({"token_policies": ["platform-ca-test"]}),
    )
    .await
    .unwrap()
    .error_for_status()
    .unwrap();
    let role: serde_json::Value = bao(
        reqwest::Method::GET,
        "auth/approle/role/platform-ca-test/role-id",
        serde_json::json!({}),
    )
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let secret: serde_json::Value = bao(
        post.clone(),
        "auth/approle/role/platform-ca-test/secret-id",
        serde_json::json!({}),
    )
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let secret_env = "AEGIS_TEST_PLATFORM_CA_SECRET_ID";
    // This test alone reads and writes this variable.
    std::env::set_var(secret_env, secret["data"]["secret_id"].as_str().unwrap());
    let store = OpenBaoSecretStore::new(SecretBackendConfig {
        address: SensitiveUrl::new(url.clone()),
        auth_method: "approle".to_string(),
        approle: SecretBackendAppRoleConfig {
            role_id: role["data"]["role_id"].as_str().unwrap().to_string(),
            secret_id_env_var: secret_env.to_string(),
        },
        namespace: None,
        tls: SecretBackendTlsConfig::default(),
    })
    .await
    .unwrap();
    let key = TransitCaKey::connect(Arc::new(store)).await.unwrap();
    let ca = PlatformCa::new(Arc::new(key)).await.unwrap();
    let now = SystemTime::now();
    let pair = ca
        .issue_with_new_key(PlatformService::TemporalWorker, now)
        .await
        .unwrap();
    verifies_under(
        ca.root_der(),
        &pair.certificate.der,
        now + Duration::from_secs(60),
    )
    .expect("a certificate signed by Transit verifies under the root it signed");
}
