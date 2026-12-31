// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The SEAL service envelope on the orchestrator's hops (AEGIS ADR-167 D2,
//! its Update of 2026-12-20 "D2 as built"): the receiver's and the caller's
//! tower layers, and `POST /v1/seal/service-attest` with a platform
//! certificate as the first proof.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use aegis_orchestrator_core::domain::node_config::SealConfig;
use aegis_orchestrator_core::infrastructure::platform_tls::ca::{
    FileCaKey, IssuedKeyPair, PlatformCa,
};
use aegis_orchestrator_core::infrastructure::platform_tls::PlatformService;
use aegis_orchestrator_core::infrastructure::seal::service::{
    default_service_roles, grpc_frame, orchestrator_verifier, AttestRefusal, SealClientLayer,
    SealServiceLayer, ServiceAttest, ServiceAttestRequest, VerifiedCaller,
};
use aegis_orchestrator_core::infrastructure::seal::signature::{
    SecurityTokenIssuer, SecurityTokenVerifier,
};
use aegis_orchestrator_proto::aegis::execution_events::v1::PublishExecutionEventRequest;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::SigningKey;
use http_body_util::{BodyExt as _, Full};
use prost::Message as _;
use seal_protocol::{
    ServiceEnvelope, SignedRequest, GRPC_METADATA_KEY, GRPC_METHOD, SERVICE_ATTEST_PATH,
};
use tonic::body::Body;
use tonic::codegen::http;
use tower::{Layer as _, ServiceExt as _};

const ISSUER: &str = "https://api.example.test";
const PUBLISH: &str = "/aegis.execution_events.v1.ExecutionEvents/Publish";
const NOW: i64 = 1_800_000_000;

/// A test key, made for these tests and used nowhere else.
const TEST_RSA_PRIVATE_PEM: &str = include_str!("fixtures/seal-test-rsa.pem");
const TEST_RSA_PUBLIC_PEM: &str = include_str!("fixtures/seal-test-rsa.pub.pem");

fn issuer() -> Arc<SecurityTokenIssuer> {
    Arc::new(
        SecurityTokenIssuer::new(TEST_RSA_PRIVATE_PEM, ISSUER, &SealConfig::default()).unwrap(),
    )
}

async fn certificate(service: PlatformService) -> (tempfile::TempDir, IssuedKeyPair) {
    let dir = tempfile::tempdir().unwrap();
    let key = FileCaKey::open_or_create(&dir.path().join("platform-ca.key")).unwrap();
    let ca = PlatformCa::new(Arc::new(key)).await.unwrap();
    let pair = ca
        .issue_with_new_key(service, SystemTime::now())
        .await
        .unwrap();
    (dir, pair)
}

fn worker_key() -> SigningKey {
    SigningKey::from_bytes(&[42; 32])
}

fn possession(key: &SigningKey, body: &[u8], now: i64) -> String {
    ServiceEnvelope::sign(
        key,
        SignedRequest {
            security_token: "",
            act_token: None,
            method: "POST",
            path_or_rpc: SERVICE_ATTEST_PATH,
            body,
        },
        now,
    )
    .unwrap()
    .to_header()
}

fn attest_body(audiences: &[&str]) -> Vec<u8> {
    serde_json::to_vec(&ServiceAttestRequest {
        audiences: audiences.iter().map(|a| a.to_string()).collect(),
        ttl_seconds: None,
    })
    .unwrap()
}

/// The worker's service token, through the attestation.
async fn worker_token(issuer: &Arc<SecurityTokenIssuer>) -> String {
    let (_dir, worker) = certificate(PlatformService::TemporalWorker).await;
    let attest = ServiceAttest::new(issuer.clone(), default_service_roles());
    let body = attest_body(&["orchestrator"]);
    attest
        .attest(
            Some(&worker.certificate.der),
            Some(&possession(&worker_key(), &body, NOW)),
            SERVICE_ATTEST_PATH,
            &body,
            NOW,
        )
        .await
        .unwrap()
        .service_token
        .expose_owned()
}

/// [`ServiceAttest::attest`] with a key held here, which signs at once.
fn attest_now(
    attest: &ServiceAttest,
    certificate: Option<&[u8]>,
    envelope: Option<&str>,
    path: &str,
    body: &[u8],
    now: i64,
) -> Result<
    aegis_orchestrator_core::infrastructure::seal::service::ServiceAttestResponse,
    AttestRefusal,
> {
    futures::executor::block_on(attest.attest(certificate, envelope, path, body, now))
}

fn publish_message() -> Vec<u8> {
    PublishExecutionEventRequest {
        execution_id: "0b6f4c1e-8d2a-4f5b-9c3d-7e1a2b3c4d5e".to_string(),
        tenant_id: "tenant-a".to_string(),
        sequence: 7,
        observed_at: "2026-12-19T21:04:05.123Z".to_string(),
        event: None,
    }
    .encode_to_vec()
}

fn grpc_request(path: &str, message: &[u8]) -> http::Request<Body> {
    http::Request::builder()
        .method("POST")
        .uri(format!("http://platform{path}"))
        .header("content-type", "application/grpc")
        .body(Body::new(Full::new(grpc_frame(message))))
        .unwrap()
}

/// What the receiver's inner service saw: the caller and the body bytes.
type Seen = Arc<Mutex<Option<(Option<VerifiedCaller>, Vec<u8>)>>>;

/// The receiver: [`SealServiceLayer`] over a service that records what it
/// was handed and answers OK.
fn receiver(
    issuer: &SecurityTokenIssuer,
    seen: Seen,
) -> impl tower::Service<
    http::Request<Body>,
    Response = http::Response<Body>,
    Error = std::convert::Infallible,
    Future = impl Send,
> + Clone {
    let verifier = Arc::new(orchestrator_verifier(issuer).unwrap());
    SealServiceLayer::new(verifier)
        .with_clock(Arc::new(|| NOW))
        .layer(tower::service_fn(move |request: http::Request<Body>| {
            let seen = seen.clone();
            async move {
                let caller = request.extensions().get::<VerifiedCaller>().cloned();
                let body = request.into_body().collect().await.unwrap().to_bytes();
                *seen.lock().unwrap() = Some((caller, body.to_vec()));
                Ok::<_, std::convert::Infallible>(http::Response::new(Body::default()))
            }
        }))
}

fn grpc_status(response: &http::Response<Body>) -> Option<String> {
    response
        .headers()
        .get("grpc-status")
        .map(|v| v.to_str().unwrap().to_string())
}

/// The caller's layer signs over the bytes it sends; the receiver's layer
/// admits the worker on ExecutionEvents and hands on the caller and the
/// body unchanged.
#[tokio::test]
async fn a_worker_call_signed_by_the_client_layer_is_admitted_with_its_caller() {
    let issuer = issuer();
    let token = worker_token(&issuer).await;
    let seen: Seen = Arc::default();
    let receiver = receiver(&issuer, seen.clone());
    let client = SealClientLayer::new(Arc::new(worker_key()), Arc::new(move || token.clone()))
        .with_clock(Arc::new(|| NOW))
        .layer(receiver);

    let message = publish_message();
    let response = client
        .oneshot(grpc_request(PUBLISH, &message))
        .await
        .unwrap();
    assert_eq!(grpc_status(&response), None, "the call was refused");
    let (caller, body) = seen
        .lock()
        .unwrap()
        .take()
        .expect("the call reached the service");
    let caller = caller.expect("no verified caller in the request's extensions");
    assert_eq!(caller.claims.role, "worker");
    assert!(caller.claims.sub.starts_with("svc:temporal-worker/"));
    assert_eq!(body, grpc_frame(&message).to_vec(), "the body was changed");
}

/// The digest covers the bytes received, never a re-encoding: a message
/// carrying a field this schema does not know is admitted over its own
/// bytes, and an envelope over the re-encoded message is refused.
#[tokio::test]
async fn the_digest_is_over_the_wire_bytes_with_an_unknown_field_not_a_re_encoding() {
    let issuer = issuer();
    let token = worker_token(&issuer).await;
    // Field 1000, varint 1: unknown to PublishExecutionEventRequest.
    let mut wire = publish_message();
    wire.extend_from_slice(&[0xC0, 0x3E, 0x01]);
    let reencoded = PublishExecutionEventRequest::decode(wire.as_slice())
        .unwrap()
        .encode_to_vec();
    assert_ne!(reencoded, wire, "the re-encoding kept the unknown field");

    let seen: Seen = Arc::default();
    let client = SealClientLayer::new(Arc::new(worker_key()), {
        let token = token.clone();
        Arc::new(move || token.clone())
    })
    .with_clock(Arc::new(|| NOW))
    .layer(receiver(&issuer, seen.clone()));
    let response = client.oneshot(grpc_request(PUBLISH, &wire)).await.unwrap();
    assert_eq!(grpc_status(&response), None, "the wire bytes were refused");
    let (_, body) = seen.lock().unwrap().take().unwrap();
    assert_eq!(body, grpc_frame(&wire).to_vec());

    let over_reencoding = ServiceEnvelope::sign(
        &worker_key(),
        SignedRequest {
            security_token: &token,
            act_token: None,
            method: GRPC_METHOD,
            path_or_rpc: PUBLISH,
            body: &reencoded,
        },
        NOW,
    )
    .unwrap();
    let mut request = grpc_request(PUBLISH, &wire);
    request.headers_mut().insert(
        GRPC_METADATA_KEY,
        http::HeaderValue::from_str(&STANDARD_NO_PAD.encode(over_reencoding.to_json())).unwrap(),
    );
    let seen: Seen = Arc::default();
    let response = receiver(&issuer, seen.clone())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(grpc_status(&response).as_deref(), Some("16"));
    assert!(
        seen.lock().unwrap().is_none(),
        "a refused call reached the service"
    );
}

async fn refused(issuer: &SecurityTokenIssuer, request: http::Request<Body>) {
    let seen: Seen = Arc::default();
    let response = receiver(issuer, seen.clone())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(
        grpc_status(&response).as_deref(),
        Some("16"),
        "not UNAUTHENTICATED"
    );
    assert!(
        seen.lock().unwrap().is_none(),
        "a refused call reached the service"
    );
}

fn signed(token: &str, path: &str, message: &[u8]) -> http::Request<Body> {
    let envelope = ServiceEnvelope::sign(
        &worker_key(),
        SignedRequest {
            security_token: token,
            act_token: None,
            method: GRPC_METHOD,
            path_or_rpc: path,
            body: message,
        },
        NOW,
    )
    .unwrap();
    let mut request = grpc_request(path, message);
    request.headers_mut().insert(
        GRPC_METADATA_KEY,
        http::HeaderValue::from_str(&STANDARD_NO_PAD.encode(envelope.to_json())).unwrap(),
    );
    request
}

/// A call with no envelope, an empty token off the attestation route, the
/// worker off ExecutionEvents, and a replay: each UNAUTHENTICATED.
#[tokio::test]
async fn the_receiver_refuses_no_envelope_an_empty_token_another_rpc_and_a_replay() {
    let issuer = issuer();
    let token = worker_token(&issuer).await;
    let message = publish_message();
    refused(&issuer, grpc_request(PUBLISH, &message)).await;
    refused(&issuer, signed("", PUBLISH, &message)).await;
    refused(
        &issuer,
        signed(
            &token,
            "/aegis.seal_gateway.v1.GatewayInvocationService/InvokeTool",
            &message,
        ),
    )
    .await;

    let seen: Seen = Arc::default();
    let receiver = receiver(&issuer, seen.clone());
    let first = receiver
        .clone()
        .oneshot(signed(&token, PUBLISH, &message))
        .await
        .unwrap();
    assert_eq!(grpc_status(&first), None);
    let replay = receiver
        .oneshot(signed(&token, PUBLISH, &message))
        .await
        .unwrap();
    assert_eq!(
        grpc_status(&replay).as_deref(),
        Some("16"),
        "the replay was admitted"
    );
}

/// A service token is no session token: the session verifier refuses it.
#[tokio::test]
async fn a_service_token_is_not_a_session_token() {
    let issuer = issuer();
    let token = worker_token(&issuer).await;
    let verifier =
        SecurityTokenVerifier::new(TEST_RSA_PUBLIC_PEM, ISSUER, &["orchestrator"]).unwrap();
    assert!(
        verifier.verify(&token).is_err(),
        "a service token passed as a session token"
    );
}

/// The attestation: the role from the certificate's SAN, the instance from
/// its serial number, audiences checked per role, at most an hour.
#[tokio::test]
async fn the_attestation_takes_identity_from_the_certificate_and_audiences_by_role() {
    let issuer = issuer();
    let (_dir, worker) = certificate(PlatformService::TemporalWorker).await;
    let attest = ServiceAttest::new(issuer.clone(), default_service_roles());
    let key = worker_key();
    let attest_with = |body: &[u8], now: i64| {
        attest_now(
            &attest,
            Some(&worker.certificate.der),
            Some(&possession(&key, body, now)),
            SERVICE_ATTEST_PATH,
            body,
            now,
        )
    };

    let body = attest_body(&["orchestrator"]);
    let issued = attest_with(&body, NOW).unwrap();
    let (_, parsed) = x509_parser::parse_x509_certificate(&worker.certificate.der).unwrap();
    let serial: String = parsed
        .tbs_certificate
        .raw_serial()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(issued.sub, format!("svc:temporal-worker/{serial}"));
    assert_eq!(issued.role, "worker");
    assert_eq!(issued.aud, vec!["orchestrator".to_string()]);
    assert_eq!(issued.expires_at, NOW + 3600);
    let header = jsonwebtoken::decode_header(issued.service_token.expose()).unwrap();
    assert_eq!(header.typ.as_deref(), Some("seal-service+jwt"));
    assert_eq!(header.kid.as_deref(), Some(issuer.kid()));
    let claims: serde_json::Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(issued.service_token.expose().split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        claims["cnf"]["jkt"],
        seal_protocol::ed25519_thumbprint(key.verifying_key().as_bytes())
    );
    assert_eq!(claims["iss"], ISSUER);

    // The same proof again is a replay.
    assert!(matches!(
        attest_with(&body, NOW),
        Err(AttestRefusal::Unauthenticated(_))
    ));

    // Every audience must be the role's: one other refuses the whole request, by name.
    for audiences in [&["gateway"][..], &["orchestrator", "gateway"][..]] {
        match attest_with(&attest_body(audiences), NOW + 1) {
            Err(AttestRefusal::Forbidden(message)) => {
                assert!(message.contains("gateway"), "{message}")
            }
            other => panic!("{audiences:?}: {other:?}"),
        }
    }

    // Nothing in the body widens identity, and a lifetime over an hour is refused.
    let widened = br#"{"audiences":["orchestrator"],"instance":"other"}"#;
    assert!(matches!(
        attest_with(widened, NOW + 2),
        Err(AttestRefusal::BadRequest(_))
    ));
    let long = br#"{"audiences":["orchestrator"],"ttl_seconds":3601}"#;
    assert!(matches!(
        attest_with(long, NOW + 3),
        Err(AttestRefusal::BadRequest(_))
    ));
}

/// Who is not attested: no certificate, a service with no role, a proof
/// carrying a token, a proof by another key than the one it names, a stale
/// proof.
#[tokio::test]
async fn the_attestation_refuses_an_unknown_caller_and_a_bad_proof() {
    let issuer = issuer();
    let attest = ServiceAttest::new(issuer.clone(), default_service_roles());
    let (_dir, worker) = certificate(PlatformService::TemporalWorker).await;
    let (_dir2, orchestrator) = certificate(PlatformService::Orchestrator).await;
    let body = attest_body(&["orchestrator"]);
    let proof = possession(&worker_key(), &body, NOW);
    let unauthenticated = |result: Result<_, AttestRefusal>| {
        assert!(
            matches!(result, Err(AttestRefusal::Unauthenticated(_))),
            "{result:?}"
        )
    };
    unauthenticated(attest_now(
        &attest,
        None,
        Some(&proof),
        SERVICE_ATTEST_PATH,
        &body,
        NOW,
    ));
    unauthenticated(attest_now(
        &attest,
        Some(&orchestrator.certificate.der),
        Some(&proof),
        SERVICE_ATTEST_PATH,
        &body,
        NOW,
    ));
    unauthenticated(attest_now(
        &attest,
        Some(&worker.certificate.der),
        None,
        SERVICE_ATTEST_PATH,
        &body,
        NOW,
    ));

    let with_token = ServiceEnvelope::sign(
        &worker_key(),
        SignedRequest {
            security_token: "a.b.c",
            act_token: None,
            method: "POST",
            path_or_rpc: SERVICE_ATTEST_PATH,
            body: &body,
        },
        NOW,
    )
    .unwrap();
    unauthenticated(attest_now(
        &attest,
        Some(&worker.certificate.der),
        Some(&with_token.to_header()),
        SERVICE_ATTEST_PATH,
        &body,
        NOW,
    ));
    let mut forged =
        ServiceEnvelope::from_header(&possession(&worker_key(), &body, NOW + 1)).unwrap();
    forged.public_key = ServiceEnvelope::from_header(&possession(
        &SigningKey::from_bytes(&[7; 32]),
        &body,
        NOW + 1,
    ))
    .unwrap()
    .public_key;
    unauthenticated(attest_now(
        &attest,
        Some(&worker.certificate.der),
        Some(&forged.to_header()),
        SERVICE_ATTEST_PATH,
        &body,
        NOW + 1,
    ));
    unauthenticated(attest_now(
        &attest,
        Some(&worker.certificate.der),
        Some(&possession(&worker_key(), &body, NOW - 31)),
        SERVICE_ATTEST_PATH,
        &body,
        NOW,
    ));
}

/// `POST /v1/seal/service-attest` is served on the platform listener beside
/// ExecutionEvents: the worker's platform certificate over mutual TLS is
/// its first proof, and a caller with no certificate is refused.
#[tokio::test]
async fn the_platform_listener_attests_the_worker_over_mutual_tls() {
    use aegis_orchestrator_core::application::execution_events::ExecutionEventIntake;
    use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
    use aegis_orchestrator_core::infrastructure::platform_tls::listener::client_config;
    use aegis_orchestrator_core::infrastructure::platform_tls::ServerIdentity;
    use aegis_orchestrator_core::infrastructure::repositories::{
        InMemoryExecutionEventReceipts, InMemoryWorkflowExecutionRepository,
    };
    use aegis_orchestrator_core::infrastructure::seal::service::{unix_now, ServiceAttestResponse};
    use aegis_orchestrator_core::infrastructure::TemporalEventListener;
    use aegis_orchestrator_core::presentation::grpc::execution_events::ExecutionEventsService;
    use aegis_orchestrator_core::presentation::grpc::platform_identity::{
        serve_platform, PlatformIdentityService, PlatformServices,
    };
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::rustls::pki_types::ServerName;
    use tokio_rustls::TlsConnector;

    let repo = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let bus = Arc::new(EventBus::new(64));
    let intake = Arc::new(ExecutionEventIntake::new(
        Arc::new(TemporalEventListener::new(bus.clone(), repo.clone())),
        repo,
        Arc::new(InMemoryExecutionEventReceipts::default()),
        bus,
    ));
    let dir = tempfile::tempdir().unwrap();
    let ca = Arc::new(
        PlatformCa::new(Arc::new(
            FileCaKey::open_or_create(&dir.path().join("platform-ca.key")).unwrap(),
        ))
        .await
        .unwrap(),
    );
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
            execution_events: Some(ExecutionEventsService::new(intake)),
            platform_identity: PlatformIdentityService::new(ca.clone(), None),
            service_attest: Some(Arc::new(ServiceAttest::new(
                issuer(),
                default_service_roles(),
            ))),
        },
    ));
    let worker = ca
        .issue_with_new_key(PlatformService::TemporalWorker, SystemTime::now())
        .await
        .unwrap();

    let post = |identity: Option<(Vec<u8>, String)>| {
        let config = client_config(
            ca.root_der(),
            PlatformService::Orchestrator,
            identity
                .as_ref()
                .map(|(der, key)| (der.as_slice(), key.as_str())),
        )
        .unwrap();
        let address = address.clone();
        async move {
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
            let channel = tonic::transport::Endpoint::from_static("http://platform")
                .connect_with_connector(connector)
                .await
                .unwrap();
            let body = attest_body(&["orchestrator"]);
            let request = http::Request::builder()
                .method("POST")
                .uri(format!("http://platform{SERVICE_ATTEST_PATH}"))
                .header("content-type", "application/json")
                .header(
                    "seal-envelope",
                    possession(&worker_key(), &body, unix_now()),
                )
                .body(Body::new(Full::new(bytes::Bytes::from(body))))
                .unwrap();
            let response = channel.oneshot(request).await.unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, body)
        }
    };

    let (status, body) = post(Some((
        worker.certificate.der.clone(),
        worker.key_pem.clone(),
    )))
    .await;
    assert_eq!(
        status,
        http::StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let issued: ServiceAttestResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(issued.role, "worker");
    assert!(issued.sub.starts_with("svc:temporal-worker/"));

    let (status, _) = post(None).await;
    assert_eq!(status, http::StatusCode::UNAUTHORIZED);
    server.abort();
}
/// `spec.platform.service_roles` defaults to the temporal worker as `worker`.
#[test]
fn the_service_role_table_defaults_to_the_worker() {
    let platform: aegis_orchestrator_core::domain::node_config::PlatformConfig =
        serde_yaml::from_str(
            "ca_key: { source: transit }\nfirst_certificates: { source: token_review }",
        )
        .unwrap();
    assert_eq!(
        platform.service_roles,
        BTreeMap::from([("temporal-worker".to_string(), "worker".to_string())])
    );
}
