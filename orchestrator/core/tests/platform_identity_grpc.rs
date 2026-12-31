//! `PlatformIdentity.IssuePlatformCertificate` on the platform listener
//! (AEGIS ADR-171 D1, Update of 2026-12-19 U3–U5): a service's first
//! certificate in Kubernetes comes from a reviewed service-account token and
//! a fixed table; a renewal comes over the caller's own mutual-TLS session.
//! The certificate names the SAN the orchestrator decided, never the CSR's.
//! In the compose stack, the orchestrator writes each service's certificate
//! into that service's own volume and renews it at half-life.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use aegis_orchestrator_core::domain::node_config::{
    FirstCertificatesConfig, PlatformCaKeyConfig, PlatformConfig,
};
use aegis_orchestrator_core::infrastructure::platform_tls::ca::PlatformCa;
use aegis_orchestrator_core::infrastructure::platform_tls::listener::client_config;
use aegis_orchestrator_core::infrastructure::platform_tls::token_review::{
    KubernetesTokenReview, ReviewError, ServiceAccount, ServiceAccountReviewer,
};
use aegis_orchestrator_core::infrastructure::platform_tls::volumes::ServiceVolumes;
use aegis_orchestrator_core::infrastructure::platform_tls::{
    open_ca, platform_san, PlatformService, ServerIdentity, CERTIFICATE_LIFETIME,
};
use aegis_orchestrator_core::presentation::grpc::platform_identity::{
    serve_platform, PlatformIdentityService, PlatformServices,
};
use aegis_orchestrator_proto::aegis::platform_identity::v1::platform_identity_client::PlatformIdentityClient;
use aegis_orchestrator_proto::aegis::platform_identity::v1::IssuePlatformCertificateRequest;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;
use tonic::transport::{Channel, Endpoint};

const NAMESPACE: &str = "aegis-system";

/// A TokenReview that knows two tokens.
struct Reviewer;

#[async_trait::async_trait]
impl ServiceAccountReviewer for Reviewer {
    async fn review(&self, token: &str) -> Result<Option<ServiceAccount>, ReviewError> {
        Ok(match token {
            "worker-token" => Some(ServiceAccount {
                namespace: NAMESPACE.to_string(),
                name: "aegis-temporal-worker".to_string(),
            }),
            "other-token" => Some(ServiceAccount {
                namespace: NAMESPACE.to_string(),
                name: "grafana".to_string(),
            }),
            _ => None,
        })
    }

    fn namespace(&self) -> &str {
        NAMESPACE
    }
}

async fn ca() -> (tempfile::TempDir, Arc<PlatformCa>) {
    let dir = tempfile::tempdir().unwrap();
    let ca = open_ca(
        &PlatformCaKeyConfig::File {
            path: dir.path().join("platform-ca.key"),
        },
        None,
    )
    .await
    .unwrap();
    (dir, Arc::new(ca))
}

async fn channel(address: &str, ca: &PlatformCa, identity: Option<(&[u8], &str)>) -> Channel {
    let config = client_config(ca.root_der(), PlatformService::Orchestrator, identity).unwrap();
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
    Endpoint::from_static("http://platform")
        .connect_with_connector(connector)
        .await
        .unwrap()
}

/// A CSR for a fresh P-256 key, asking for a SAN it must not get.
fn csr() -> (Vec<u8>, String) {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = rcgen::CertificateParams::default();
    params.subject_alt_names = vec![rcgen::SanType::URI(
        rcgen::string::Ia5String::try_from("spiffe://aegis/platform/orchestrator").unwrap(),
    )];
    let request = params.serialize_request(&key).unwrap();
    (request.der().to_vec(), key.serialize_pem())
}

fn certificate_der(pem: &str) -> Vec<u8> {
    let (_, block) = x509_parser::pem::parse_x509_pem(pem.as_bytes()).unwrap();
    block.contents
}

#[tokio::test]
async fn a_first_certificate_comes_from_a_reviewed_service_account_and_a_renewal_from_the_session()
{
    let (_dir, ca) = ca().await;
    let identity = Arc::new(
        ServerIdentity::issue(ca.clone(), SystemTime::now())
            .await
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(serve_platform(
        listener,
        identity,
        PlatformServices {
            execution_events: None,
            platform_identity: PlatformIdentityService::new(ca.clone(), Some(Arc::new(Reviewer))),
            service_attest: None,
        },
    ));

    // First certificate: no client certificate, the worker's token.
    let mut anonymous = PlatformIdentityClient::new(channel(&address, &ca, None).await);
    let (csr_der, key_pem) = csr();
    let first = anonymous
        .issue_platform_certificate(IssuePlatformCertificateRequest {
            csr_der: csr_der.clone(),
            service_account_token: Some("worker-token".to_string()),
        })
        .await
        .unwrap()
        .into_inner();
    let first_der = certificate_der(&first.certificate_pem);
    assert_eq!(
        platform_san(&first_der).as_deref(),
        Some("spiffe://aegis/platform/temporal-worker"),
        "the SAN is the reviewed account's, not the CSR's"
    );
    assert_eq!(first.trust_bundle_pem, ca.trust_bundle_pem());
    let not_after = chrono::DateTime::parse_from_rfc3339(&first.not_after).unwrap();
    let lifetime = not_after.timestamp() - chrono::Utc::now().timestamp();
    assert!(
        lifetime > 0 && lifetime <= CERTIFICATE_LIFETIME.as_secs() as i64,
        "{lifetime}"
    );

    // A token for an account outside the table, an unknown token, or none.
    for (token, says) in [
        (Some("other-token"), "aegis-system/grafana"),
        (Some("forged"), "not authenticated"),
        (None, "no client certificate and no service-account token"),
    ] {
        let refused = anonymous
            .issue_platform_certificate(IssuePlatformCertificateRequest {
                csr_der: csr_der.clone(),
                service_account_token: token.map(str::to_string),
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{token:?}");
        assert!(refused.message().contains(says), "{}", refused.message());
    }

    // Renewal: over the worker's session, with no token; the SAN is the
    // session's.
    let mut worker =
        PlatformIdentityClient::new(channel(&address, &ca, Some((&first_der, &key_pem))).await);
    let (renewal_csr, _) = csr();
    let renewed = worker
        .issue_platform_certificate(IssuePlatformCertificateRequest {
            csr_der: renewal_csr.clone(),
            service_account_token: None,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        platform_san(&certificate_der(&renewed.certificate_pem)).as_deref(),
        Some("spiffe://aegis/platform/temporal-worker")
    );

    // A session and a token at once is not a renewal or a first request.
    let refused = worker
        .issue_platform_certificate(IssuePlatformCertificateRequest {
            csr_der: renewal_csr,
            service_account_token: Some("worker-token".to_string()),
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);

    // A CSR that is not one.
    let refused = worker
        .issue_platform_certificate(IssuePlatformCertificateRequest {
            csr_der: vec![1, 2, 3],
            service_account_token: None,
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    server.abort();
}

#[tokio::test]
async fn without_token_review_a_first_certificate_is_never_issued_over_the_wire() {
    let (_dir, ca) = ca().await;
    let identity = Arc::new(
        ServerIdentity::issue(ca.clone(), SystemTime::now())
            .await
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(serve_platform(
        listener,
        identity,
        PlatformServices {
            execution_events: None,
            platform_identity: PlatformIdentityService::new(ca.clone(), None),
            service_attest: None,
        },
    ));
    let mut anonymous = PlatformIdentityClient::new(channel(&address, &ca, None).await);
    let refused = anonymous
        .issue_platform_certificate(IssuePlatformCertificateRequest {
            csr_der: csr().0,
            service_account_token: Some("worker-token".to_string()),
        })
        .await
        .unwrap_err();
    assert_eq!(refused.code(), tonic::Code::PermissionDenied);
    assert!(
        refused
            .message()
            .contains("spec.platform.first_certificates"),
        "{}",
        refused.message()
    );
    server.abort();
}

/// The apiserver's `tokenreviews` API, as far as the orchestrator uses it.
#[derive(Clone, Default)]
struct Apiserver {
    seen: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
}

async fn token_reviews(
    axum::extract::State(apiserver): axum::extract::State<Apiserver>,
    headers: axum::http::HeaderMap,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> axum::Json<serde_json::Value> {
    let bearer = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    apiserver.seen.lock().unwrap().push((bearer, body.clone()));
    let token = body["spec"]["token"].as_str().unwrap_or_default();
    axum::Json(match token {
        "worker-token" => serde_json::json!({
            "apiVersion": "authentication.k8s.io/v1",
            "kind": "TokenReview",
            "status": {
                "authenticated": true,
                "user": { "username": "system:serviceaccount:aegis-system:aegis-temporal-worker" }
            }
        }),
        "person-token" => serde_json::json!({
            "status": { "authenticated": true, "user": { "username": "jeshua" } }
        }),
        _ => serde_json::json!({ "status": { "authenticated": false, "error": "invalid token" } }),
    })
}

#[tokio::test]
async fn token_review_asks_the_apiserver_as_the_orchestrator_and_reads_the_service_account() {
    let apiserver = Apiserver::default();
    let app = axum::Router::new()
        .route(
            "/apis/authentication.k8s.io/v1/tokenreviews",
            axum::routing::post(token_reviews),
        )
        .with_state(apiserver.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let dir = tempfile::tempdir().unwrap();
    let own_token = dir.path().join("token");
    std::fs::write(&own_token, "orchestrator-sa-token\n").unwrap();
    let review =
        KubernetesTokenReview::new(url, own_token.clone(), None, "aegis-system".into()).unwrap();

    assert_eq!(
        review.review("worker-token").await.unwrap(),
        Some(ServiceAccount {
            namespace: "aegis-system".to_string(),
            name: "aegis-temporal-worker".to_string(),
        })
    );
    assert_eq!(review.review("person-token").await.unwrap(), None);
    assert_eq!(review.review("forged").await.unwrap(), None);
    assert_eq!(review.namespace(), "aegis-system");

    // The orchestrator's own token is re-read on each review: a projected
    // token rotates on disk.
    std::fs::write(&own_token, "rotated-sa-token").unwrap();
    review.review("worker-token").await.unwrap();
    let seen = apiserver.seen.lock().unwrap().clone();
    assert_eq!(seen[0].0, "Bearer orchestrator-sa-token");
    assert_eq!(seen.last().unwrap().0, "Bearer rotated-sa-token");
    assert_eq!(seen[0].1["kind"], "TokenReview");
    assert_eq!(seen[0].1["apiVersion"], "authentication.k8s.io/v1");
    assert_eq!(seen[0].1["spec"]["token"], "worker-token");
    server.abort();
}

#[test]
fn only_the_workers_own_account_in_the_orchestrators_namespace_maps_to_a_san() {
    let account = |namespace: &str, name: &str| ServiceAccount {
        namespace: namespace.to_string(),
        name: name.to_string(),
    };
    assert_eq!(
        PlatformService::for_service_account(
            &account("aegis-system", "aegis-temporal-worker"),
            "aegis-system"
        ),
        Some(PlatformService::TemporalWorker)
    );
    assert_eq!(
        PlatformService::for_service_account(
            &account("tenant-ns", "aegis-temporal-worker"),
            "aegis-system"
        ),
        None
    );
    assert_eq!(
        PlatformService::for_service_account(
            &account("aegis-system", "aegis-runtime"),
            "aegis-system"
        ),
        None,
        "the orchestrator issues its own certificate in-process"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn each_compose_service_gets_its_certificate_in_its_own_volume_renewed_at_half_life() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, ca) = ca().await;
    let volumes = tempfile::tempdir().unwrap();
    let worker_dir = volumes.path().join("temporal-worker");
    std::fs::create_dir(&worker_dir).unwrap();
    let writer = ServiceVolumes::new(
        ca.clone(),
        vec![(PlatformService::TemporalWorker, worker_dir.clone())],
    );

    let start = SystemTime::now();
    assert_eq!(
        writer.write_due(start).await.unwrap(),
        vec![PlatformService::TemporalWorker]
    );
    let certificate = std::fs::read_to_string(worker_dir.join("cert.pem")).unwrap();
    let key = std::fs::read_to_string(worker_dir.join("key.pem")).unwrap();
    assert!(key.contains("PRIVATE KEY"));
    assert_eq!(
        std::fs::read_to_string(worker_dir.join("ca.pem")).unwrap(),
        ca.trust_bundle_pem()
    );
    assert_eq!(
        platform_san(&certificate_der(&certificate)).as_deref(),
        Some("spiffe://aegis/platform/temporal-worker")
    );
    assert_eq!(
        std::fs::metadata(worker_dir.join("key.pem"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Not yet half-way: nothing is rewritten.
    assert!(writer
        .write_due(start + CERTIFICATE_LIFETIME / 2 - Duration::from_secs(60))
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        std::fs::read_to_string(worker_dir.join("cert.pem")).unwrap(),
        certificate
    );

    // Past half-life: a new key and certificate.
    assert_eq!(
        writer
            .write_due(start + CERTIFICATE_LIFETIME / 2 + Duration::from_secs(60))
            .await
            .unwrap(),
        vec![PlatformService::TemporalWorker]
    );
    assert_ne!(
        std::fs::read_to_string(worker_dir.join("cert.pem")).unwrap(),
        certificate
    );
    assert_ne!(
        std::fs::read_to_string(worker_dir.join("key.pem")).unwrap(),
        key
    );
}

#[test]
fn spec_platform_names_how_first_certificates_are_issued() {
    let kubernetes: PlatformConfig = serde_yaml::from_str(
        "ca_key: { source: transit }\nfirst_certificates: { source: token_review }",
    )
    .unwrap();
    assert_eq!(
        kubernetes.first_certificates,
        FirstCertificatesConfig::TokenReview
    );

    let compose: PlatformConfig = serde_yaml::from_str(
        "ca_key: { source: file, path: /app/data/platform-ca.key }\n\
         first_certificates:\n  source: volumes\n  services:\n    temporal-worker: /app/platform/temporal-worker\n",
    )
    .unwrap();
    assert_eq!(
        compose.first_certificates,
        FirstCertificatesConfig::Volumes {
            services: BTreeMap::from([(
                "temporal-worker".to_string(),
                PathBuf::from("/app/platform/temporal-worker")
            )])
        }
    );
    assert_eq!(
        compose.first_certificates.volume_services().unwrap(),
        vec![(
            PlatformService::TemporalWorker,
            PathBuf::from("/app/platform/temporal-worker")
        )]
    );

    // Not saying how a service gets its first certificate is an error, and
    // so is naming a service that is not a platform client.
    assert!(serde_yaml::from_str::<PlatformConfig>("ca_key: { source: transit }").is_err());
    let unknown: PlatformConfig = serde_yaml::from_str(
        "ca_key: { source: transit }\n\
         first_certificates:\n  source: volumes\n  services:\n    orchestrator: /tmp/x\n",
    )
    .unwrap();
    assert_eq!(
        unknown
            .first_certificates
            .volume_services()
            .unwrap_err()
            .to_string(),
        "spec.platform.first_certificates.services names orchestrator, which is not a \
         platform client (temporal-worker, fuse-daemon)"
    );
}
