// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The connection to the SeaweedFS filer's gRPC
//!
//! With `spec.storage.seaweedfs.grpc_tls` the orchestrator shows the filer a
//! certificate and trusts only the CA it is given. The certificate is short
//! lived and is renewed in its files, so the files are looked at again every
//! minute and a new certificate opens a new connection; calls under way end
//! on the one they began on. Files that cannot be used leave the open
//! connection as it is. Without the setting the connection is plaintext.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** The channel `seaweedfs_chunks` and
//!   `seaweedfs_metadata_events` speak to the filer on

use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};

use crate::domain::node_config::FilerGrpcTlsConfig;
use crate::domain::storage::StorageError;
use crate::infrastructure::cluster::cluster_tls::choose_tls_provider;

/// How often the certificate's files are looked at again.
pub(crate) const LOOK_AGAIN: Duration = Duration::from_secs(60);

/// The certificate, its key and the CA, PEM, as they were read.
#[derive(Clone, PartialEq)]
pub(crate) struct TlsFiles {
    cert: Vec<u8>,
    key: Vec<u8>,
    ca: Vec<u8>,
}

/// Where the filer's gRPC is, and how it is spoken to.
#[derive(Debug, Clone)]
pub(crate) struct FilerGrpc {
    /// `host:port`.
    address: String,
    tls: Option<FilerGrpcTlsConfig>,
}

impl FilerGrpc {
    pub(crate) fn at(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            tls: None,
        }
    }

    pub(crate) fn with_tls(mut self, tls: FilerGrpcTlsConfig) -> Self {
        self.tls = Some(tls);
        self
    }

    pub(crate) fn uri(&self) -> String {
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        format!("{scheme}://{}", self.address)
    }

    /// The certificate's files as they are now; `None` without TLS.
    pub(crate) async fn files(&self) -> Result<Option<TlsFiles>, String> {
        let Some(tls) = &self.tls else {
            return Ok(None);
        };
        Ok(Some(TlsFiles {
            cert: read(&tls.cert_path, "certificate").await?,
            key: read(&tls.key_path, "private key").await?,
            ca: read(&tls.ca_cert, "CA certificate").await?,
        }))
    }

    /// The endpoint to dial, showing the certificate of `files`.
    pub(crate) fn endpoint(&self, files: Option<&TlsFiles>) -> Result<Endpoint, String> {
        let endpoint = Endpoint::from_shared(self.uri()).map_err(|e| e.to_string())?;
        let Some(tls) = &self.tls else {
            return Ok(endpoint);
        };
        let files = files.ok_or("the file store's TLS files were not read")?;
        choose_tls_provider();
        let mut config = ClientTlsConfig::new()
            .identity(Identity::from_pem(&files.cert, &files.key))
            .ca_certificate(Certificate::from_pem(&files.ca));
        if let Some(name) = &tls.server_name {
            config = config.domain_name(name.as_str());
        }
        endpoint.tls_config(config).map_err(|e| e.to_string())
    }
}

async fn read(path: &str, what: &str) -> Result<Vec<u8>, String> {
    tokio::fs::read(path)
        .await
        .map_err(|e| format!("reading the file store's TLS {what} at {path}: {e}"))
}

struct OpenChannel {
    channel: Channel,
    files: Option<TlsFiles>,
    looked: Instant,
}

/// The one channel to the filer's gRPC, opened on first use.
pub(crate) struct FilerChannel {
    grpc: FilerGrpc,
    open: Mutex<Option<OpenChannel>>,
}

impl FilerChannel {
    pub(crate) fn new(grpc: FilerGrpc) -> Self {
        Self {
            grpc,
            open: Mutex::new(None),
        }
    }

    pub(crate) fn grpc(&self) -> &FilerGrpc {
        &self.grpc
    }

    /// The channel to call on at `now`.
    pub(crate) async fn get(&self, now: Instant) -> Result<Channel, StorageError> {
        let mut open = self.open.lock().await;
        let Some(current) = open.as_mut() else {
            let files = self.grpc.files().await.map_err(|e| self.unavailable(e))?;
            let channel = self
                .connect(files.as_ref())
                .await
                .map_err(|e| self.unavailable(e))?;
            *open = Some(OpenChannel {
                channel: channel.clone(),
                files,
                looked: now,
            });
            return Ok(channel);
        };
        if self.grpc.tls.is_some() && now.duration_since(current.looked) >= LOOK_AGAIN {
            current.looked = now;
            if let Err(e) = self.renew(current).await {
                tracing::warn!(
                    error = %e,
                    "the file store's new certificate could not be used; the connection stays on the one before"
                );
            }
        }
        Ok(current.channel.clone())
    }

    /// Open a new channel when the certificate's files have changed.
    async fn renew(&self, current: &mut OpenChannel) -> Result<(), String> {
        let files = self.grpc.files().await?;
        if files != current.files {
            current.channel = self.connect(files.as_ref()).await?;
            current.files = files;
        }
        Ok(())
    }

    async fn connect(&self, files: Option<&TlsFiles>) -> Result<Channel, String> {
        self.grpc
            .endpoint(files)?
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .connect()
            .await
            .map_err(|e| e.to_string())
    }

    fn unavailable(&self, reason: String) -> StorageError {
        StorageError::Unavailable(format!("filer gRPC {}: {reason}", self.grpc.uri()))
    }

    /// The certificate the open channel shows.
    #[cfg(test)]
    pub(crate) async fn presents(&self) -> Option<Vec<u8>> {
        let open = self.open.lock().await;
        Some(open.as_ref()?.files.as_ref()?.cert.clone())
    }
}
