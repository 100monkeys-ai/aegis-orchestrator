// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The platform CA (AEGIS ADR-171 D1, Update U1, U2)
//!
//! The CA's key is chosen by configuration and never falls back:
//!
//! - [`TransitCaKey`]: the OpenBao Transit key [`TRANSIT_KEY`]
//!   (`ecdsa-p256`). Each to-be-signed part is signed by `transit/sign`, and
//!   the private key never leaves OpenBao. Transit's default `asn1`
//!   marshaling and `sha2-256` give exactly the DER ECDSA-with-SHA256
//!   signature X.509 needs.
//! - [`FileCaKey`]: without OpenBao (the `aegis init` compose stack), a P-256
//!   key file in the orchestrator's data volume, mode 0600, made at first
//!   start, never sent and never logged. There the CA's store is the
//!   orchestrator's data volume.
//!
//! [`PlatformCa`] builds the root, self-signed by the same key, and issues
//! 24-hour certificates whose one URI SAN names the service.
//!
//! The root's fields are fixed (subject, serial, validity), so a restart
//! builds the same trust anchor: rustls trusts a root by its subject and
//! key, and ECDSA's random signature bytes never change which certificates
//! verify.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use base64::Engine;
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName,
    DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, PublicKeyData,
    SanType, SerialNumber, SignatureAlgorithm, SigningKey, PKCS_ECDSA_P256_SHA256,
};
use time::OffsetDateTime;
use tokio_rustls::rustls::pki_types::CertificateSigningRequestDer;

use super::{PlatformService, CERTIFICATE_LIFETIME};

/// The Transit key that is the CA's key where OpenBao is configured.
pub const TRANSIT_KEY: &str = "platform-ca";

/// The root's subject common name.
pub const ROOT_COMMON_NAME: &str = "AEGIS platform CA";

/// The DER header of a P-256 SubjectPublicKeyInfo; the uncompressed point
/// (65 bytes) follows it.
const P256_SPKI_HEADER: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CaError {
    /// The CA's key could not be read or could not sign.
    #[error("the platform CA's key: {0}")]
    Key(String),
    /// A certificate could not be built.
    #[error("the platform CA could not build a certificate: {0}")]
    Certificate(String),
    /// A certificate request was refused.
    #[error("the certificate request was refused: {0}")]
    Request(String),
}

/// The CA's key: ECDSA P-256 with SHA-256, signatures in DER.
#[async_trait]
pub trait CaKey: Send + Sync {
    /// The key's uncompressed P-256 point.
    fn public_point(&self) -> &[u8];
    /// The DER signature of `message`.
    async fn sign(&self, message: &[u8]) -> Result<Vec<u8>, CaError>;
}

/// What [`TransitCaKey`] needs of OpenBao: the Transit client the
/// orchestrator already holds (`OpenBaoSecretStore`).
#[async_trait]
pub trait TransitSigning: Send + Sync {
    /// The latest version of `key` and its public key, as a PEM
    /// SubjectPublicKeyInfo.
    async fn transit_public_key(&self, key: &str) -> Result<(u64, String), String>;
    /// Transit's signature of `data` under `version` of `key`,
    /// `vault:v<version>:<base64 DER>`.
    async fn transit_sign_version(
        &self,
        key: &str,
        version: u64,
        data: &[u8],
    ) -> Result<String, String>;
}

/// The CA's key in OpenBao Transit.
pub struct TransitCaKey {
    backend: Arc<dyn TransitSigning>,
    version: u64,
    point: Vec<u8>,
}

impl TransitCaKey {
    /// Read the key's latest version. A key that cannot be read, or is not
    /// P-256, is an error: the platform listener does not start (U1).
    pub async fn connect(backend: Arc<dyn TransitSigning>) -> Result<Self, CaError> {
        let (version, pem) = backend.transit_public_key(TRANSIT_KEY).await.map_err(|e| {
            CaError::Key(format!("Transit key {TRANSIT_KEY} could not be read: {e}"))
        })?;
        let point = p256_point_from_spki_pem(&pem).map_err(|e| {
            CaError::Key(format!("Transit key {TRANSIT_KEY} is not ecdsa-p256: {e}"))
        })?;
        Ok(Self {
            backend,
            version,
            point,
        })
    }
}

#[async_trait]
impl CaKey for TransitCaKey {
    fn public_point(&self) -> &[u8] {
        &self.point
    }

    async fn sign(&self, message: &[u8]) -> Result<Vec<u8>, CaError> {
        let signature = self
            .backend
            .transit_sign_version(TRANSIT_KEY, self.version, message)
            .await
            .map_err(|e| CaError::Key(format!("transit/sign/{TRANSIT_KEY} failed: {e}")))?;
        let prefix = format!("vault:v{}:", self.version);
        let encoded = signature.strip_prefix(&prefix).ok_or_else(|| {
            CaError::Key(format!(
                "transit/sign/{TRANSIT_KEY} answered a signature without the prefix {prefix}"
            ))
        })?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|e| CaError::Key(format!("transit/sign/{TRANSIT_KEY}: {e}")))
    }
}

/// The CA's key as a file in the orchestrator's data volume.
pub struct FileCaKey {
    pair: KeyPair,
    point: Vec<u8>,
}

impl FileCaKey {
    /// Open the key at `path`, or make it when there is none. The file is
    /// written once with mode 0600 and never logged. A file another user
    /// can read is refused.
    pub fn open_or_create(path: &Path) -> Result<Self, CaError> {
        let pem = match std::fs::read_to_string(path) {
            Ok(pem) => {
                refuse_loose_mode(path)?;
                pem
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => create_key_file(path)?,
            Err(e) => {
                return Err(CaError::Key(format!(
                    "{} could not be read: {e}",
                    path.display()
                )))
            }
        };
        let pair = KeyPair::from_pem(&pem)
            .map_err(|e| CaError::Key(format!("{} holds no key: {e}", path.display())))?;
        if pair.algorithm() != &PKCS_ECDSA_P256_SHA256 {
            return Err(CaError::Key(format!(
                "{} holds a key that is not P-256",
                path.display()
            )));
        }
        let point = pair.der_bytes().to_vec();
        Ok(Self { pair, point })
    }
}

#[cfg(unix)]
fn refuse_loose_mode(path: &Path) -> Result<(), CaError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .map_err(|e| CaError::Key(format!("{}: {e}", path.display())))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(CaError::Key(format!(
            "{} has mode {:o}; the CA key must be 0600",
            path.display(),
            mode & 0o777
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn refuse_loose_mode(_path: &Path) -> Result<(), CaError> {
    Ok(())
}

fn create_key_file(path: &Path) -> Result<String, CaError> {
    use std::io::Write;
    let pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|e| CaError::Key(format!("a P-256 key could not be made: {e}")))?;
    let pem = pair.serialize_pem();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| CaError::Key(format!("{}: {e}", dir.display())))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| CaError::Key(format!("{} could not be made: {e}", path.display())))?;
    file.write_all(pem.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| CaError::Key(format!("{} could not be written: {e}", path.display())))?;
    Ok(pem)
}

#[async_trait]
impl CaKey for FileCaKey {
    fn public_point(&self) -> &[u8] {
        &self.point
    }

    async fn sign(&self, message: &[u8]) -> Result<Vec<u8>, CaError> {
        SigningKey::sign(&self.pair, message).map_err(|e| CaError::Key(e.to_string()))
    }
}

/// Where the CA's key is, as configured (U1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaKeySource {
    /// The Transit key [`TRANSIT_KEY`].
    Transit,
    /// A key file, in the orchestrator's data volume.
    File(PathBuf),
}

/// The uncompressed point of a PEM P-256 SubjectPublicKeyInfo.
pub fn p256_point_from_spki_pem(pem: &str) -> Result<Vec<u8>, String> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|e| format!("the public key is not PEM: {e}"))?;
    match der.strip_prefix(&P256_SPKI_HEADER[..]) {
        Some(point) if point.len() == 65 && point[0] == 0x04 => Ok(point.to_vec()),
        _ => Err("the public key is not an uncompressed P-256 key".to_string()),
    }
}

/// rcgen signs synchronously. This runs on a blocking thread and waits
/// for the CA key's (possibly remote) signature.
struct BlockingSigner {
    key: Arc<dyn CaKey>,
    handle: tokio::runtime::Handle,
}

impl PublicKeyData for BlockingSigner {
    fn der_bytes(&self) -> &[u8] {
        self.key.public_point()
    }

    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ECDSA_P256_SHA256
    }
}

impl SigningKey for BlockingSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        self.handle.block_on(self.key.sign(message)).map_err(|e| {
            tracing::error!("{e}");
            rcgen::Error::RemoteKeyError
        })
    }
}

/// Run `build` with the CA key as rcgen's signer, off the async threads.
async fn with_signer<R: Send + 'static>(
    key: Arc<dyn CaKey>,
    build: impl FnOnce(BlockingSigner) -> Result<R, rcgen::Error> + Send + 'static,
) -> Result<R, CaError> {
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || build(BlockingSigner { key, handle }))
        .await
        .map_err(|e| CaError::Certificate(e.to_string()))?
        .map_err(|e| CaError::Certificate(e.to_string()))
}

/// A certificate the CA issued.
#[derive(Debug, Clone)]
pub struct IssuedCertificate {
    pub der: Vec<u8>,
    pub not_before: SystemTime,
    pub not_after: SystemTime,
}

impl IssuedCertificate {
    /// Half its life: a service renews from here (U4).
    pub fn renew_at(&self) -> SystemTime {
        let life = self
            .not_after
            .duration_since(self.not_before)
            .unwrap_or_default();
        self.not_before + life / 2
    }

    pub fn needs_renewal(&self, now: SystemTime) -> bool {
        now >= self.renew_at()
    }

    pub fn pem(&self) -> String {
        pem_block("CERTIFICATE", &self.der)
    }
}

/// A PEM block of `der`.
pub fn pem_block(label: &str, der: &[u8]) -> String {
    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in body.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap_or_default());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// A key and the certificate issued for it, for a service whose key the
/// orchestrator makes: its own server certificate, and the compose volumes
/// (U3).
pub struct IssuedKeyPair {
    pub certificate: IssuedCertificate,
    /// PKCS#8 PEM. Written to the service's own volume, never logged.
    pub key_pem: String,
}

/// The platform CA.
pub struct PlatformCa {
    key: Arc<dyn CaKey>,
    root_der: Vec<u8>,
}

fn root_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut subject = DistinguishedName::new();
    subject.push(DnType::OrganizationName, "AEGIS");
    subject.push(DnType::CommonName, ROOT_COMMON_NAME);
    params.distinguished_name = subject;
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params.serial_number = Some(SerialNumber::from_slice(&[1]));
    params.not_before = rcgen::date_time_ymd(2026, 1, 1);
    params.not_after = rcgen::date_time_ymd(2036, 1, 1);
    params
}

fn leaf_params(service: PlatformService, now: SystemTime) -> Result<CertificateParams, CaError> {
    let mut params = CertificateParams::default();
    let mut subject = DistinguishedName::new();
    subject.push(DnType::CommonName, service.name());
    params.distinguished_name = subject;
    let san = service
        .san()
        .try_into()
        .map_err(|e: rcgen::Error| CaError::Certificate(e.to_string()))?;
    params.subject_alt_names = vec![SanType::URI(san)];
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    params.use_authority_key_identifier_extension = true;
    params.serial_number = Some(SerialNumber::from_slice(uuid::Uuid::new_v4().as_bytes()));
    params.not_before = to_offset(now)?;
    params.not_after = to_offset(now + CERTIFICATE_LIFETIME)?;
    Ok(params)
}

fn to_offset(at: SystemTime) -> Result<OffsetDateTime, CaError> {
    let seconds = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|e| CaError::Certificate(e.to_string()))?
        .as_secs();
    OffsetDateTime::from_unix_timestamp(seconds as i64)
        .map_err(|e| CaError::Certificate(e.to_string()))
}

/// Seconds-precision, as the certificate holds it.
fn truncated(at: SystemTime) -> SystemTime {
    let seconds = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
}

impl PlatformCa {
    /// Build the root with `key`.
    pub async fn new(key: Arc<dyn CaKey>) -> Result<Self, CaError> {
        let root_der = with_signer(key.clone(), |signer| {
            root_params()
                .self_signed(&signer)
                .map(|cert| cert.der().to_vec())
        })
        .await?;
        Ok(Self { key, root_der })
    }

    /// The root, DER.
    pub fn root_der(&self) -> &[u8] {
        &self.root_der
    }

    /// The trust bundle published to services: the root, PEM.
    pub fn trust_bundle_pem(&self) -> String {
        pem_block("CERTIFICATE", &self.root_der)
    }

    /// Issue `service` a certificate for the key of `csr_der`, valid from
    /// `now` for [`CERTIFICATE_LIFETIME`]. The CSR's signature must verify
    /// (it proves the key), and its key must be P-256. Every name and
    /// extension it asks for is ignored: the certificate names `service`
    /// only.
    pub async fn issue_for_csr(
        &self,
        service: PlatformService,
        csr_der: &[u8],
        now: SystemTime,
    ) -> Result<IssuedCertificate, CaError> {
        let request = CertificateSigningRequestParams::from_der(
            &CertificateSigningRequestDer::from(csr_der.to_vec()),
        )
        .map_err(|e| CaError::Request(format!("the CSR does not verify: {e}")))?;
        if request.public_key.algorithm() != &PKCS_ECDSA_P256_SHA256 {
            return Err(CaError::Request(
                "the CSR's key is not ECDSA P-256".to_string(),
            ));
        }
        let leaf = leaf_params(service, now)?;
        let der = with_signer(self.key.clone(), move |signer| {
            let issuer = Issuer::new(root_params(), signer);
            leaf.signed_by(&request.public_key, &issuer)
                .map(|cert| cert.der().to_vec())
        })
        .await?;
        Ok(IssuedCertificate {
            der,
            not_before: truncated(now),
            not_after: truncated(now) + CERTIFICATE_LIFETIME,
        })
    }

    /// Make a key for `service` and issue it a certificate.
    pub async fn issue_with_new_key(
        &self,
        service: PlatformService,
        now: SystemTime,
    ) -> Result<IssuedKeyPair, CaError> {
        let pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|e| CaError::Certificate(format!("a P-256 key could not be made: {e}")))?;
        let csr = CertificateParams::default()
            .serialize_request(&pair)
            .map_err(|e| CaError::Certificate(e.to_string()))?;
        let certificate = self.issue_for_csr(service, csr.der(), now).await?;
        Ok(IssuedKeyPair {
            certificate,
            key_pem: pair.serialize_pem(),
        })
    }
}
