// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A first certificate in the compose stack: per-service volumes
//! (ADR-171 Update U3)
//!
//! Each platform client service has its own volume, mounted read-write into
//! the orchestrator and read-only into that service alone. The orchestrator
//! writes `cert.pem`, `key.pem` (mode 0600) and `ca.pem` there and renews
//! them at half-life; the service re-reads them. No service sees another's
//! key.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use super::ca::{CaError, PlatformCa};
use super::PlatformService;

/// Why a service's volume could not be written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VolumeError {
    #[error(transparent)]
    Ca(#[from] CaError),
    #[error("{service}'s platform volume {path}: {error}")]
    Write {
        service: &'static str,
        path: String,
        error: String,
    },
}

pub struct ServiceVolumes {
    ca: Arc<PlatformCa>,
    services: Vec<(PlatformService, PathBuf)>,
    renew_at: tokio::sync::Mutex<HashMap<PlatformService, SystemTime>>,
}

impl ServiceVolumes {
    pub fn new(ca: Arc<PlatformCa>, services: Vec<(PlatformService, PathBuf)>) -> Self {
        Self {
            ca,
            services,
            renew_at: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Write a new key and certificate for every service never written by
    /// this process or past half-life at `now`; the services written.
    pub async fn write_due(&self, now: SystemTime) -> Result<Vec<PlatformService>, VolumeError> {
        let mut renew_at = self.renew_at.lock().await;
        let mut written = Vec::new();
        for (service, dir) in &self.services {
            if renew_at.get(service).is_some_and(|at| now < *at) {
                continue;
            }
            let issued = self.ca.issue_with_new_key(*service, now).await?;
            let failed = |path: &Path, error: std::io::Error| VolumeError::Write {
                service: service.name(),
                path: path.display().to_string(),
                error: error.to_string(),
            };
            for (name, contents, mode) in [
                ("ca.pem", self.ca.trust_bundle_pem(), 0o644),
                ("key.pem", issued.key_pem.clone(), 0o600),
                ("cert.pem", issued.certificate.pem(), 0o644),
            ] {
                let path = dir.join(name);
                write_replacing(&path, contents.as_bytes(), mode)
                    .map_err(|error| failed(&path, error))?;
            }
            renew_at.insert(*service, issued.certificate.renew_at());
            written.push(*service);
        }
        Ok(written)
    }

    /// Check every minute, writing what is due.
    pub fn spawn_renewal(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                tick.tick().await;
                if let Err(e) = self.write_due(SystemTime::now()).await {
                    tracing::error!("a platform service's certificate was not renewed: {e}");
                }
            }
        })
    }
}

/// Write `path` whole, through a file beside it renamed over it, so a reader
/// never sees half a file; the file has `mode` from its creation.
fn write_replacing(path: &Path, contents: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write;
    let partial = path.with_extension("partial");
    let _ = std::fs::remove_file(&partial);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut file = options.open(&partial)?;
    file.write_all(contents)?;
    file.sync_all()?;
    std::fs::rename(&partial, path)
}
