// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The platform listener (AEGIS ADR-171 D2, Update U4, U5)
//!
//! A rustls server for platform RPCs, reused by every platform listener:
//!
//! - its certificate is a [`SwappableCertificate`]: a renewal swaps it in
//!   place, new handshakes present the new certificate and open connections
//!   finish on the old one, and nothing restarts;
//! - its client verifier trusts the platform root only. A certificate from
//!   any other CA (the cluster CA too) fails the handshake, and the failure
//!   is logged with the certificate's SAN. A handshake without a
//!   certificate is allowed, because a service asks for its first
//!   certificate without one; every RPC but that one then refuses it
//!   ([`super::authorize`]);
//! - [`incoming`] accepts TCP connections, completes each handshake on its
//!   own task, and yields the TLS streams for tonic's `serve_with_incoming`.
//!   tonic then gives each RPC the peer's certificates
//!   (`Request::peer_certs`).
//!
//! The cluster TLS (`spec.cluster.tls`) is separate and unchanged.

use std::sync::{Arc, RwLock};

use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::client::danger::HandshakeSignatureValid;
use tokio_rustls::rustls::crypto::ring::default_provider;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use tokio_rustls::rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert, WebPkiClientVerifier};
use tokio_rustls::rustls::sign::CertifiedKey;
use tokio_rustls::rustls::{
    DigitallySignedStruct, DistinguishedName, Error as TlsError, RootCertStore, ServerConfig,
    SignatureScheme,
};
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;
use tokio_stream::wrappers::ReceiverStream;

/// Why the platform listener could not be set up.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the platform listener: {0}")]
pub struct ListenerError(pub String);

fn provider() -> Arc<CryptoProvider> {
    Arc::new(default_provider())
}

/// The server's certificate and key, swapped in place on renewal.
#[derive(Debug)]
pub struct SwappableCertificate {
    current: RwLock<Arc<CertifiedKey>>,
}

fn certified_key(certificate_der: &[u8], key_pem: &str) -> Result<CertifiedKey, ListenerError> {
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
        .map_err(|e| ListenerError(format!("the server key is not PEM: {e}")))?;
    let signing = provider()
        .key_provider
        .load_private_key(key)
        .map_err(|e| ListenerError(format!("the server key: {e}")))?;
    Ok(CertifiedKey::new(
        vec![CertificateDer::from(certificate_der.to_vec())],
        signing,
    ))
}

impl SwappableCertificate {
    pub fn new(certificate_der: &[u8], key_pem: &str) -> Result<Arc<Self>, ListenerError> {
        Ok(Arc::new(Self {
            current: RwLock::new(Arc::new(certified_key(certificate_der, key_pem)?)),
        }))
    }

    /// Present `certificate_der` from the next handshake on.
    pub fn swap(&self, certificate_der: &[u8], key_pem: &str) -> Result<(), ListenerError> {
        let next = Arc::new(certified_key(certificate_der, key_pem)?);
        *self
            .current
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
        Ok(())
    }

    /// The certificate presented now, DER.
    pub fn current_der(&self) -> Vec<u8> {
        self.current
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cert
            .first()
            .map(|der| der.as_ref().to_vec())
            .unwrap_or_default()
    }
}

impl ResolvesServerCert for SwappableCertificate {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(
            self.current
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        )
    }
}

/// The platform root's verifier, with every refusal logged with the
/// presented certificate's SAN.
#[derive(Debug)]
struct LoggingVerifier {
    inner: Arc<dyn ClientCertVerifier>,
}

impl ClientCertVerifier for LoggingVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        self.inner
            .verify_client_cert(end_entity, intermediates, now)
            .inspect_err(|e| {
                let sans = super::uri_sans(end_entity.as_ref());
                let san = if sans.is_empty() {
                    "none".to_string()
                } else {
                    sans.join(",")
                };
                tracing::warn!(
                    san,
                    "the platform listener refused a client certificate: {e}"
                );
            })
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// The platform listener's TLS configuration: `certificate` as the server's,
/// client certificates verified against `root_der` alone.
pub fn server_config(
    root_der: &[u8],
    certificate: Arc<SwappableCertificate>,
) -> Result<Arc<ServerConfig>, ListenerError> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(root_der.to_vec()))
        .map_err(|e| ListenerError(format!("the platform root: {e}")))?;
    let inner = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider())
        .allow_unauthenticated()
        .build()
        .map_err(|e| ListenerError(format!("the client verifier: {e}")))?;
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| ListenerError(e.to_string()))?
        .with_client_cert_verifier(Arc::new(LoggingVerifier { inner }))
        .with_cert_resolver(certificate);
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(Arc::new(config))
}

/// Whether the trust bundle `bundle_pem` (as a service is given it) verifies
/// `leaf_der`, a certificate the platform CA issued: the same check the
/// listener makes of a client, against those roots alone.
pub fn bundle_verifies(bundle_pem: &str, leaf_der: &[u8]) -> Result<(), ListenerError> {
    let mut roots = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(bundle_pem.as_bytes()) {
        let certificate =
            certificate.map_err(|e| ListenerError(format!("the bundle is not PEM: {e}")))?;
        roots
            .add(certificate)
            .map_err(|e| ListenerError(format!("a certificate in the bundle: {e}")))?;
    }
    if roots.is_empty() {
        return Err(ListenerError("the bundle holds no certificate".to_string()));
    }
    WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider())
        .build()
        .map_err(|e| ListenerError(format!("the bundle's verifier: {e}")))?
        .verify_client_cert(
            &CertificateDer::from(leaf_der.to_vec()),
            &[],
            UnixTime::now(),
        )
        .map(|_| ())
        .map_err(|e| {
            ListenerError(format!(
                "the bundle does not verify the CA's certificate: {e}"
            ))
        })
}

/// The TLS connections accepted on `listener`, for tonic's
/// `serve_with_incoming`. Each handshake runs on its own task, so a slow
/// client holds no one else up; a failed handshake is logged and dropped.
pub fn incoming(
    listener: TcpListener,
    config: Arc<ServerConfig>,
) -> ReceiverStream<Result<TlsStream<TcpStream>, std::io::Error>> {
    let (sender, receiver) = tokio::sync::mpsc::channel(64);
    let acceptor = TlsAcceptor::from(config);
    tokio::spawn(async move {
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    if sender.send(Err(e)).await.is_err() {
                        return;
                    }
                    continue;
                }
            };
            let acceptor = acceptor.clone();
            let accepted = sender.clone();
            tokio::spawn(async move {
                match acceptor.accept(stream).await {
                    Ok(tls) => {
                        let _ = accepted.send(Ok(tls)).await;
                    }
                    Err(e) => {
                        tracing::warn!(%peer, "a platform TLS handshake failed: {e}");
                    }
                }
            });
            if sender.is_closed() {
                return;
            }
        }
    });
    ReceiverStream::new(receiver)
}

/// A client's check of a platform server: its chain ends at the platform
/// root, and its URI SAN is `expected`. Platform certificates name no DNS
/// host, so the TLS server name is not compared.
#[derive(Debug)]
struct PlatformServerVerifier {
    roots: RootCertStore,
    expected: String,
    provider: Arc<CryptoProvider>,
}

impl tokio_rustls::rustls::client::danger::ServerCertVerifier for PlatformServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &tokio_rustls::rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<tokio_rustls::rustls::client::danger::ServerCertVerified, TlsError> {
        let parsed = tokio_rustls::rustls::server::ParsedCertificate::try_from(end_entity)?;
        tokio_rustls::rustls::client::verify_server_cert_signed_by_trust_anchor(
            &parsed,
            &self.roots,
            intermediates,
            now,
            self.provider.signature_verification_algorithms.all,
        )?;
        if super::platform_san(end_entity.as_ref()).as_deref() != Some(self.expected.as_str()) {
            return Err(TlsError::General(format!(
                "the server is not {}",
                self.expected
            )));
        }
        Ok(tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        tokio_rustls::rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        tokio_rustls::rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A platform client's TLS configuration: it trusts `root_der`, expects
/// the server `server`, and presents `identity` (certificate DER and key
/// PEM) when it has one.
pub fn client_config(
    root_der: &[u8],
    server: super::PlatformService,
    identity: Option<(&[u8], &str)>,
) -> Result<Arc<tokio_rustls::rustls::ClientConfig>, ListenerError> {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(root_der.to_vec()))
        .map_err(|e| ListenerError(format!("the platform root: {e}")))?;
    let verifier = Arc::new(PlatformServerVerifier {
        roots,
        expected: server.san(),
        provider: provider(),
    });
    let builder = tokio_rustls::rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| ListenerError(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let mut config = match identity {
        Some((certificate_der, key_pem)) => {
            let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
                .map_err(|e| ListenerError(format!("the client key is not PEM: {e}")))?;
            builder
                .with_client_auth_cert(vec![CertificateDer::from(certificate_der.to_vec())], key)
                .map_err(|e| ListenerError(format!("the client certificate: {e}")))?
        }
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(Arc::new(config))
}
