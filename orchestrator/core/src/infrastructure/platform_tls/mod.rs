// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Platform identity: mutual TLS between platform services (AEGIS ADR-171)
//!
//! A platform service, such as the temporal worker, is known by the URI SAN
//! of a certificate from the platform CA, `spiffe://aegis/platform/<service>`
//! (D1). The platform CA is not the cluster CA (`spec.cluster.tls`), and
//! neither trusts the other.
//!
//! - [`ca`]: the CA, whose key is the OpenBao Transit key `platform-ca`, or,
//!   without OpenBao, a key file in the orchestrator's data volume (Update
//!   U1). It issues 24-hour certificates (U2).
//! - [`listener`]: the platform listener, a rustls server whose certificate
//!   is swapped in place on renewal (U4, U5).
//! - [`authorize`]: each RPC checks its caller's SAN against [`PlatformRpc::callers`],
//!   a fixed table (D2). Every refusal is logged with the SAN.
//!
//! A platform certificate never names a tenant. An RPC that acts for one
//! names it in its message (D3).

pub mod ca;
pub mod listener;
#[cfg(test)]
mod tests;
pub mod token_review;
pub mod volumes;

use std::time::Duration;

/// Every platform SAN starts with this.
pub const SAN_PREFIX: &str = "spiffe://aegis/platform/";

/// A service certificate's lifetime (D1).
pub const CERTIFICATE_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);

/// The services that hold platform certificates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlatformService {
    /// The orchestrator itself, as the platform listener's server.
    Orchestrator,
    /// aegis-temporal-worker.
    TemporalWorker,
    /// The host's FUSE daemon (`aegis fuse-daemon`, ADR-107), FsalService's
    /// only caller (zaru ITEM-1462). Its certificate is written into its own
    /// directory on the host (Update U3).
    FuseDaemon,
}

impl PlatformService {
    /// The services that call platform RPCs, and so are issued client
    /// certificates.
    pub const CLIENTS: &'static [PlatformService] =
        &[PlatformService::TemporalWorker, PlatformService::FuseDaemon];

    pub fn name(self) -> &'static str {
        match self {
            PlatformService::Orchestrator => "orchestrator",
            PlatformService::TemporalWorker => "temporal-worker",
            PlatformService::FuseDaemon => "fuse-daemon",
        }
    }

    /// The service's URI SAN.
    pub fn san(self) -> String {
        format!("{SAN_PREFIX}{}", self.name())
    }

    /// The service a Kubernetes service account is, by a fixed table: the
    /// account's name, in the orchestrator's own `namespace` (Update U3).
    /// The orchestrator issues its own certificate in-process, so no account
    /// maps to it.
    pub fn for_service_account(
        account: &token_review::ServiceAccount,
        namespace: &str,
    ) -> Option<Self> {
        if account.namespace != namespace {
            return None;
        }
        match account.name.as_str() {
            "aegis-temporal-worker" => Some(PlatformService::TemporalWorker),
            _ => None,
        }
    }

    /// A platform client named by its service name, as in
    /// `spec.platform.first_certificates.services`.
    pub fn client_named(name: &str) -> Option<Self> {
        Self::CLIENTS
            .iter()
            .copied()
            .find(|service| service.name() == name)
    }

    /// The service a SAN names, if it names one.
    pub fn from_san(san: &str) -> Option<Self> {
        let name = san.strip_prefix(SAN_PREFIX)?;
        [
            PlatformService::Orchestrator,
            PlatformService::TemporalWorker,
            PlatformService::FuseDaemon,
        ]
        .into_iter()
        .find(|service| service.name() == name)
    }
}

/// The RPCs served on the platform listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformRpc {
    /// The worker's workflow events (AEGIS ADR-170).
    ExecutionEvents,
    /// A renewal (Update U4): the caller's own SAN only.
    IssuePlatformCertificate,
}

impl PlatformRpc {
    pub fn name(self) -> &'static str {
        match self {
            PlatformRpc::ExecutionEvents => "ExecutionEvents",
            PlatformRpc::IssuePlatformCertificate => "IssuePlatformCertificate",
        }
    }

    /// The fixed table of who may call what (D2).
    pub fn callers(self) -> &'static [PlatformService] {
        match self {
            PlatformRpc::ExecutionEvents => &[PlatformService::TemporalWorker],
            PlatformRpc::IssuePlatformCertificate => PlatformService::CLIENTS,
        }
    }
}

/// Why a platform call was refused. Its `Display` is the logged sentence.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("{rpc} refused: the caller presented no platform certificate")]
    NoCertificate { rpc: &'static str },
    #[error("{rpc} refused: the caller's certificate names no platform SAN")]
    NoPlatformSan { rpc: &'static str },
    #[error("{rpc} refused: SAN {san} may not call it")]
    NotInTable { rpc: &'static str, san: String },
}

/// The platform SAN of a DER certificate, if it has one: its first URI SAN
/// under [`SAN_PREFIX`].
pub fn platform_san(certificate: &[u8]) -> Option<String> {
    uri_sans(certificate)
        .into_iter()
        .find(|san| san.starts_with(SAN_PREFIX))
}

/// Every URI SAN of a DER certificate; none when it does not parse.
pub fn uri_sans(certificate: &[u8]) -> Vec<String> {
    use x509_parser::extensions::GeneralName;
    let Ok((_, parsed)) = x509_parser::parse_x509_certificate(certificate) else {
        return Vec::new();
    };
    let Ok(Some(san)) = parsed.subject_alternative_name() else {
        return Vec::new();
    };
    san.value
        .general_names
        .iter()
        .filter_map(|name| match name {
            GeneralName::URI(uri) => Some((*uri).to_string()),
            _ => None,
        })
        .collect()
}

/// Check the caller of `rpc` against the table, from the certificate it
/// presented on the platform listener (`peer_certificate`, the end-entity
/// certificate, already verified against the platform root by the
/// listener). A refusal is logged with the SAN.
pub fn authorize_certificate(
    rpc: PlatformRpc,
    peer_certificate: Option<&[u8]>,
) -> Result<PlatformService, Refusal> {
    let refusal = match peer_certificate {
        None => Refusal::NoCertificate { rpc: rpc.name() },
        Some(der) => match platform_san(der) {
            None => Refusal::NoPlatformSan { rpc: rpc.name() },
            Some(san) => match PlatformService::from_san(&san) {
                Some(service) if rpc.callers().contains(&service) => return Ok(service),
                _ => Refusal::NotInTable {
                    rpc: rpc.name(),
                    san,
                },
            },
        },
    };
    let san = match &refusal {
        Refusal::NotInTable { san, .. } => san.as_str(),
        _ => "none",
    };
    tracing::warn!(rpc = rpc.name(), san, "{refusal}");
    Err(refusal)
}

/// [`authorize_certificate`] for a tonic request on the platform listener.
#[allow(clippy::result_large_err)]
pub fn authorize<T>(
    rpc: PlatformRpc,
    request: &tonic::Request<T>,
) -> Result<PlatformService, tonic::Status> {
    let certificates = request.peer_certs();
    let end_entity = certificates
        .as_ref()
        .and_then(|chain| chain.first())
        .map(|der| der.as_ref());
    authorize_certificate(rpc, end_entity)
        .map_err(|refusal| tonic::Status::permission_denied(refusal.to_string()))
}

/// The orchestrator's own certificate on the platform listener, issued
/// in-process (U2) and renewed at half-life in place (U4).
pub struct ServerIdentity {
    ca: std::sync::Arc<ca::PlatformCa>,
    certificate: std::sync::Arc<listener::SwappableCertificate>,
    issued: tokio::sync::Mutex<ca::IssuedCertificate>,
}

impl ServerIdentity {
    /// Issue the orchestrator's certificate at `now`.
    pub async fn issue(
        ca: std::sync::Arc<ca::PlatformCa>,
        now: std::time::SystemTime,
    ) -> Result<Self, ServerIdentityError> {
        let pair = ca
            .issue_with_new_key(PlatformService::Orchestrator, now)
            .await?;
        let certificate =
            listener::SwappableCertificate::new(&pair.certificate.der, &pair.key_pem)?;
        Ok(Self {
            ca,
            certificate,
            issued: tokio::sync::Mutex::new(pair.certificate),
        })
    }

    /// What the listener presents; give it to [`listener::server_config`].
    pub fn certificate(&self) -> std::sync::Arc<listener::SwappableCertificate> {
        self.certificate.clone()
    }

    /// The listener's TLS configuration.
    pub fn server_config(
        &self,
    ) -> Result<std::sync::Arc<tokio_rustls::rustls::ServerConfig>, listener::ListenerError> {
        listener::server_config(self.ca.root_der(), self.certificate())
    }

    /// From half-life on, issue a new certificate with a new key and
    /// present it from the next handshake. Answers whether it renewed.
    pub async fn renew_if_due(
        &self,
        now: std::time::SystemTime,
    ) -> Result<bool, ServerIdentityError> {
        let mut issued = self.issued.lock().await;
        if !issued.needs_renewal(now) {
            return Ok(false);
        }
        let pair = self
            .ca
            .issue_with_new_key(PlatformService::Orchestrator, now)
            .await?;
        self.certificate
            .swap(&pair.certificate.der, &pair.key_pem)?;
        *issued = pair.certificate;
        tracing::info!(
            san = PlatformService::Orchestrator.san(),
            "renewed the platform listener's certificate"
        );
        Ok(true)
    }

    /// Check every minute, by the system clock, whether renewal is due. A
    /// failed renewal is logged and retried; the old certificate serves
    /// until it expires.
    pub fn spawn_renewal(self: std::sync::Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                tick.tick().await;
                if let Err(e) = self.renew_if_due(std::time::SystemTime::now()).await {
                    tracing::error!("the platform listener's certificate was not renewed: {e}");
                }
            }
        })
    }
}

/// Why the orchestrator's platform certificate could not be issued or
/// renewed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServerIdentityError {
    #[error(transparent)]
    Ca(#[from] ca::CaError),
    #[error(transparent)]
    Listener(#[from] listener::ListenerError),
}

/// Why the platform listener does not start. Nothing falls back: a CA key
/// configured in one place is read there or the listener stays down, saying
/// why (ADR-171 Update U1).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlatformStartError {
    #[error(
        "spec.platform is not configured: the platform listener, where the temporal worker \
         publishes run events, needs it (port, and ca_key: {{ source: transit }} or \
         {{ source: file, path: ... }})"
    )]
    NotConfigured,
    #[error(
        "spec.platform.ca_key is transit, but spec.secrets.backend names no OpenBao: \
         the platform listener does not start"
    )]
    NoSecretsBackend,
    #[error("the platform CA: {0}: the platform listener does not start")]
    Ca(#[from] ca::CaError),
}

/// The platform CA over the key `spec.platform.ca_key` names: the Transit
/// key through `transit`, the OpenBao of `spec.secrets.backend`, or the key
/// file, made on the first start.
pub async fn open_ca(
    key: &crate::domain::node_config::PlatformCaKeyConfig,
    transit: Option<std::sync::Arc<dyn ca::TransitSigning>>,
) -> Result<ca::PlatformCa, PlatformStartError> {
    use crate::domain::node_config::PlatformCaKeyConfig;
    let key: std::sync::Arc<dyn ca::CaKey> = match key {
        PlatformCaKeyConfig::Transit => {
            let backend = transit.ok_or(PlatformStartError::NoSecretsBackend)?;
            std::sync::Arc::new(ca::TransitCaKey::connect(backend).await?)
        }
        PlatformCaKeyConfig::File { path } => {
            std::sync::Arc::new(ca::FileCaKey::open_or_create(path)?)
        }
    };
    Ok(ca::PlatformCa::new(key).await?)
}
