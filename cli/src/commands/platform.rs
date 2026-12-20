// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis platform`: the platform CA of AEGIS ADR-171.
//!
//! `aegis platform trust-bundle --check <file>` says whether a deployed
//! trust bundle still verifies the certificates the platform CA issues now,
//! and exits non-zero when it does not. The bundle itself is never printed
//! for a person to copy: a deployment names it as `((platform.trust_bundle))`
//! in a host or provider state, and the orchestrator resolves it when the
//! state is applied. The CA's key is never read out.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use aegis_orchestrator_core::domain::node_config::{NodeConfigManifest, PlatformCaKeyConfig};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::platform_tls::ca::PlatformCa;
use aegis_orchestrator_core::infrastructure::platform_tls::listener::bundle_verifies;
use aegis_orchestrator_core::infrastructure::platform_tls::{
    open_ca, PlatformService, PlatformStartError,
};
use aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager;
use anyhow::{bail, Context, Result};
use clap::Subcommand;

#[derive(Subcommand)]
pub enum PlatformCommand {
    /// Check a deployed trust bundle against the platform CA
    TrustBundle {
        /// The bundle to check: exit non-zero when it does not verify the
        /// certificates the CA issues now
        #[arg(long, value_name = "FILE")]
        check: PathBuf,
    },
}

pub async fn handle_command(command: PlatformCommand, config_path: Option<PathBuf>) -> Result<()> {
    let config = NodeConfigManifest::load_or_default(config_path)?;
    let ca = open_configured_ca(&config).await?;
    match command {
        PlatformCommand::TrustBundle { check: file } => {
            check_bundle(&ca, &file).await?;
            println!(
                "{} verifies the platform CA's current certificates",
                file.display()
            );
            Ok(())
        }
    }
}

/// The CA `spec.platform.ca_key` names. A key file that is not there is an
/// error: this command never makes a CA.
pub async fn open_configured_ca(config: &NodeConfigManifest) -> Result<PlatformCa> {
    let platform = config
        .spec
        .platform
        .as_ref()
        .ok_or(PlatformStartError::NotConfigured)?;
    let transit = match &platform.ca_key {
        PlatformCaKeyConfig::Transit => {
            let backend = config
                .spec
                .secrets
                .as_ref()
                .and_then(|secrets| secrets.backend.as_ref())
                .ok_or(PlatformStartError::NoSecretsBackend)?;
            SecretsManager::from_config(backend, Arc::new(EventBus::new(16)))
                .await
                .context("spec.secrets.backend")?
                .transit()
        }
        PlatformCaKeyConfig::File { path } => {
            if !path.exists() {
                bail!(
                    "spec.platform.ca_key names the key file {}, which is not there: \
                     run this where the orchestrator runs",
                    path.display()
                );
            }
            None
        }
    };
    Ok(open_ca(&platform.ca_key, transit).await?)
}

/// Whether the bundle in `file` verifies a certificate the CA issues now.
pub async fn check_bundle(ca: &PlatformCa, file: &Path) -> Result<()> {
    let bundle = std::fs::read_to_string(file)
        .with_context(|| format!("the trust bundle {}", file.display()))?;
    let leaf = ca
        .issue_with_new_key(PlatformService::Orchestrator, SystemTime::now())
        .await?;
    bundle_verifies(&bundle, &leaf.certificate.der)
        .with_context(|| format!("{} is stale or not the platform CA's", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(key: &Path) -> NodeConfigManifest {
        let mut config = NodeConfigManifest::default();
        config.spec.platform = Some(
            serde_yaml::from_str(&format!(
                "ca_key: {{ source: file, path: {} }}\nfirst_certificates: {{ source: token_review }}",
                key.display()
            ))
            .unwrap(),
        );
        config
    }

    /// AEGIS ADR-171: the bundle a Kubernetes worker is given is the CA's
    /// root alone, it verifies what the CA issues, and a stale one is
    /// caught.
    #[tokio::test]
    async fn the_trust_bundle_is_the_roots_alone_and_a_stale_one_is_caught() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("platform-ca.key");
        // The daemon makes the key on its first start.
        open_ca(&PlatformCaKeyConfig::File { path: key.clone() }, None)
            .await
            .unwrap();

        let ca = open_configured_ca(&config(&key)).await.unwrap();
        let bundle = ca.trust_bundle_pem();
        assert!(bundle.starts_with("-----BEGIN CERTIFICATE-----"));
        assert!(!bundle.contains("PRIVATE KEY"));

        let deployed = dir.path().join("ca.pem");
        std::fs::write(&deployed, &bundle).unwrap();
        check_bundle(&ca, &deployed).await.unwrap();

        // A bundle from another CA (a key replaced since the bundle was
        // committed) does not verify, and says which file.
        let other_key = dir.path().join("other.key");
        let other = open_ca(&PlatformCaKeyConfig::File { path: other_key }, None)
            .await
            .unwrap();
        let stale = dir.path().join("stale.pem");
        std::fs::write(&stale, other.trust_bundle_pem()).unwrap();
        let refused = check_bundle(&ca, &stale).await.unwrap_err();
        assert!(
            format!("{refused:#}").contains("stale.pem is stale"),
            "{refused:#}"
        );

        // Not PEM at all.
        std::fs::write(&stale, "not a certificate").unwrap();
        assert!(check_bundle(&ca, &stale).await.is_err());
    }

    #[tokio::test]
    async fn a_key_file_that_is_not_there_is_an_error_and_no_ca_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("platform-ca.key");
        let refused = open_configured_ca(&config(&key)).await.err().unwrap();
        assert!(
            refused.to_string().contains("which is not there"),
            "{refused}"
        );
        assert!(!key.exists());

        let unconfigured = open_configured_ca(&NodeConfigManifest::default())
            .await
            .err()
            .unwrap();
        assert!(unconfigured
            .to_string()
            .starts_with("spec.platform is not configured"));
    }
}
