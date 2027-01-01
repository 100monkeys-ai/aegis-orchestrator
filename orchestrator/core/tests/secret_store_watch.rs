// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether a node's own OpenBao answers and is unlocked (ADR-152 D9.2,
//! aegis-architecture ITEM-362), against a stand-in for its health address.

use std::sync::atomic::Ordering;

use aegis_orchestrator_core::domain::node_config::{
    SecretBackendAppRoleConfig, SecretBackendConfig, SecretBackendTlsConfig,
};
use aegis_orchestrator_core::domain::secrets::SensitiveUrl;
use aegis_orchestrator_core::infrastructure::secret_store_watch::SecretStoreWatch;
use mockito::Matcher;

fn at(address: String) -> SecretBackendConfig {
    SecretBackendConfig {
        address: SensitiveUrl::new(address),
        auth_method: "approle".to_string(),
        approle: SecretBackendAppRoleConfig {
            role_id: "role".to_string(),
            secret_id_env_var: "UNSET".to_string(),
        },
        namespace: None,
        tls: SecretBackendTlsConfig::default(),
    }
}

/// What the watch says of a store whose health address answers `status`.
async fn answers_at(status: usize) -> bool {
    let mut server = mockito::Server::new_async().await;
    let health = server
        .mock("GET", "/v1/sys/health")
        .match_query(Matcher::AllOf(vec![
            Matcher::UrlEncoded("standbyok".into(), "true".into()),
            Matcher::UrlEncoded("perfstandbyok".into(), "true".into()),
        ]))
        .with_status(status)
        .create_async()
        .await;
    // A slash at the end of the address is not doubled.
    let watch = SecretStoreWatch::new(&at(format!("{}/", server.url()))).unwrap();
    let answers = watch.answers();
    assert!(!answers.load(Ordering::Relaxed), "nothing was asked yet");
    watch.ask().await;
    health.assert_async().await;
    answers.load(Ordering::Relaxed)
}

#[tokio::test]
async fn an_unlocked_store_answers_and_a_locked_or_empty_one_does_not() {
    assert!(answers_at(200).await, "unlocked");
    assert!(!answers_at(503).await, "locked");
    assert!(!answers_at(501).await, "not initialised");
}

#[tokio::test]
async fn a_store_that_is_not_there_does_not_answer() {
    // Nothing listens on port 1.
    let gone = SecretStoreWatch::new(&at("http://127.0.0.1:1".to_string())).unwrap();
    gone.ask().await;
    assert!(!gone.answers().load(Ordering::Relaxed));
}
