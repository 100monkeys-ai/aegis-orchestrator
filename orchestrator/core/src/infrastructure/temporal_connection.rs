// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The connection to the Temporal server
//!
//! With `spec.temporal.tls` the orchestrator shows Temporal's frontend its own
//! platform certificate (AEGIS ADR-171) and trusts only the CA the setting
//! names. The certificate is issued here, held in memory, lives 24 hours and
//! is replaced at half of them: a new certificate opens a new connection, and
//! calls under way end on the one they began on. Without the setting the
//! connection is plaintext, as before.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** The channel every call to Temporal's gRPC goes over

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use tokio::sync::Mutex;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};

use super::cluster::cluster_tls::choose_tls_provider;
use super::platform_tls::ca::{IssuedCertificate, PlatformCa};
use super::platform_tls::PlatformService;
use crate::domain::node_config::TemporalTlsConfig;

/// How long a connection may take to open, its TLS handshake included.
const OPENS_WITHIN: Duration = Duration::from_secs(10);

/// The pause after a renewal that failed, before it is tried again.
const TRY_AGAIN: Duration = Duration::from_secs(60);

struct Secured {
    config: TemporalTlsConfig,
    ca: Arc<PlatformCa>,
}

struct Open {
    channel: Channel,
    /// What the channel shows; `None` in plaintext.
    certificate: Option<IssuedCertificate>,
    /// Before this, no renewal is tried again.
    not_before: SystemTime,
}

/// The one connection to the Temporal server, opened on first use.
pub struct TemporalConnection {
    uri: String,
    secured: Option<Secured>,
    open: Mutex<Option<Open>>,
}

impl TemporalConnection {
    /// The connection to `address` (`host:port`, or a URI) without TLS.
    pub fn plaintext(address: &str) -> Result<Self> {
        Self::configured(address, None, None)
    }

    /// The connection to `address` as `spec.temporal.tls` says, with a
    /// certificate of the platform CA `ca`.
    ///
    /// # Errors
    ///
    /// The setting is there, but the platform CA is not open, or the address
    /// is a plaintext one: the connection never falls back.
    pub fn configured(
        address: &str,
        tls: Option<&TemporalTlsConfig>,
        ca: Option<Arc<PlatformCa>>,
    ) -> Result<Self> {
        let secured = match tls {
            Some(config) => Some(Secured {
                config: config.clone(),
                ca: ca.context("spec.temporal.tls is set, but the platform CA did not open")?,
            }),
            None => None,
        };
        if secured.is_some() && address.starts_with("http://") {
            bail!("spec.temporal.tls is set, but spec.temporal.address is a plaintext address");
        }
        let scheme = if secured.is_some() { "https" } else { "http" };
        let uri = if address.contains("://") {
            address.to_string()
        } else {
            format!("{scheme}://{address}")
        };
        Ok(Self {
            uri,
            secured,
            open: Mutex::new(None),
        })
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// The channel to call on now.
    pub async fn channel(&self) -> Result<Channel> {
        self.channel_at(SystemTime::now()).await
    }

    pub(crate) async fn channel_at(&self, now: SystemTime) -> Result<Channel> {
        let mut open = self.open.lock().await;
        let Some(current) = open.as_mut() else {
            let opened = self.connect(now).await?;
            let channel = opened.channel.clone();
            *open = Some(opened);
            return Ok(channel);
        };
        let due = current
            .certificate
            .as_ref()
            .is_some_and(|certificate| certificate.needs_renewal(now));
        if due && now >= current.not_before {
            let began = tokio::time::Instant::now();
            match self.connect(now).await {
                Ok(renewed) => *current = renewed,
                Err(e) => {
                    current.not_before = now + began.elapsed() + TRY_AGAIN;
                    tracing::warn!(
                        error = %format!("{e:#}"),
                        "The connection to Temporal was not renewed; the open one is kept"
                    );
                }
            }
        }
        Ok(current.channel.clone())
    }

    /// Every call waits for this one, so it does not wait for ever.
    async fn connect(&self, now: SystemTime) -> Result<Open> {
        tokio::time::timeout(OPENS_WITHIN, self.dial(now))
            .await
            .context("Temporal did not answer in time")?
    }

    async fn dial(&self, now: SystemTime) -> Result<Open> {
        let mut endpoint = Channel::from_shared(self.uri.clone())
            .context("Invalid Temporal address")?
            .timeout(Duration::from_secs(10));
        let mut certificate = None;
        if let Some(secured) = &self.secured {
            choose_tls_provider();
            let path = &secured.config.ca_cert;
            let trusted = tokio::fs::read(path)
                .await
                .with_context(|| format!("reading spec.temporal.tls.ca_cert at {path}"))?;
            let issued = secured
                .ca
                .issue_with_new_key(PlatformService::Orchestrator, now)
                .await
                .context("issuing the certificate for Temporal")?;
            let mut tls = ClientTlsConfig::new()
                .identity(Identity::from_pem(
                    issued.certificate.pem(),
                    &issued.key_pem,
                ))
                .ca_certificate(Certificate::from_pem(trusted));
            if let Some(name) = &secured.config.server_name {
                tls = tls.domain_name(name.as_str());
            }
            endpoint = endpoint
                .tls_config(tls)
                .context("configuring TLS for Temporal")?;
            certificate = Some(issued.certificate);
        }
        let channel = endpoint
            .connect()
            .await
            .context("Failed to connect to Temporal server")?;
        Ok(Open {
            channel,
            certificate,
            not_before: now,
        })
    }

    /// The certificate the open connection shows, DER.
    #[cfg(test)]
    pub(crate) async fn presents(&self) -> Option<Vec<u8>> {
        let open = self.open.lock().await;
        Some(open.as_ref()?.certificate.as_ref()?.der.clone())
    }
}
