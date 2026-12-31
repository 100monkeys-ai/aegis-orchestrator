// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The orchestrator does not start without its platform CA (AEGIS ADR-170
//! D4, ADR-171): the platform listener is the only way the temporal worker
//! reports a run's events, so a missing or unusable `spec.platform` stops
//! the start and names the setting.

use super::*;
use aegis_orchestrator_core::infrastructure::platform_tls::PlatformStartError;

#[tokio::test]
async fn a_daemon_without_spec_platform_does_not_start_and_names_it() {
    let refused = open_platform_ca(&NodeConfigManifest::default(), None)
        .await
        .err()
        .expect("no platform CA, no start");
    assert!(matches!(refused, PlatformStartError::NotConfigured));
    assert!(
        refused
            .to_string()
            .starts_with("spec.platform is not configured"),
        "{refused}"
    );
}

#[tokio::test]
async fn a_transit_ca_key_without_a_secrets_backend_does_not_start_and_names_it() {
    let mut config = NodeConfigManifest::default();
    config.spec.platform = Some(
        serde_yaml::from_str(
            "ca_key: { source: transit }\nfirst_certificates: { source: token_review }",
        )
        .unwrap(),
    );
    let refused = open_platform_ca(&config, None)
        .await
        .err()
        .expect("no OpenBao, no Transit key, no start");
    assert!(matches!(refused, PlatformStartError::NoSecretsBackend));
    assert_eq!(
        refused.to_string(),
        "spec.platform.ca_key is transit, but spec.secrets.backend names no OpenBao"
    );
}

#[tokio::test]
async fn a_file_ca_key_opens_and_its_root_is_the_trust_bundle_value() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = NodeConfigManifest::default();
    config.spec.platform = Some(
        serde_yaml::from_str(&format!(
            "ca_key: {{ source: file, path: {} }}\nfirst_certificates: {{ source: token_review }}",
            dir.path().join("platform-ca.key").display()
        ))
        .unwrap(),
    );
    let ca = open_platform_ca(&config, None).await.unwrap();
    assert_eq!(
        platform_values(&ca, config.spec.platform.as_ref()).get("trust_bundle"),
        Some(ca.trust_bundle_pem().as_str())
    );
}

/// A fresh host: the generated config names a CA key file that does not
/// exist yet, and the daemon makes it on its first start, P-256, 0600, and
/// keeps it on every later start. No one makes it by hand.
#[tokio::test]
async fn the_generated_config_starts_on_a_fresh_host_and_keeps_its_key() {
    let state = tempfile::tempdir().unwrap();
    let template = include_str!("../../templates/config-minimal.yaml")
        .replace("/var/lib/aegis", &state.path().display().to_string());
    let config: NodeConfigManifest = serde_yaml::from_str(&template).unwrap();
    let key = state.path().join("platform-ca.key");
    assert!(!key.exists());

    let first = open_platform_ca(&config, None).await.unwrap();
    let made = std::fs::read(&key).expect("the first start makes the key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    let second = open_platform_ca(&config, None).await.unwrap();
    assert_eq!(
        std::fs::read(&key).unwrap(),
        made,
        "a later start keeps the key"
    );
    // A bundle deployed after the first start still verifies what the CA
    // issues after the second.
    let leaf = second
        .issue_with_new_key(
            aegis_orchestrator_core::infrastructure::platform_tls::PlatformService::Orchestrator,
            std::time::SystemTime::now(),
        )
        .await
        .unwrap();
    aegis_orchestrator_core::infrastructure::platform_tls::listener::bundle_verifies(
        &first.trust_bundle_pem(),
        &leaf.certificate.der,
    )
    .unwrap();
}
