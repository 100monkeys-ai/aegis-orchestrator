// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The keys an enrolling edge pins, at a relay (zaru ITEM-1864, Q-79)
//!
//! Core seals every edge command and is the only holder of the SEAL issuer
//! key. An edge that enrols at a Relay Coordinator still has to pin the
//! public half, so the relay reads it from where core publishes it, over
//! HTTPS from the SEAL issuer's own origin, and hands on that.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;

use crate::infrastructure::log_sanitizer::sanitize_url;
use crate::infrastructure::workload_identity_jwks::{
    parse_jwks, IssuerKeyType, JwksSource, JWKS_CACHE_TTL, JWKS_REFRESH_INTERVAL,
};

/// Where core publishes the SEAL issuer's public keys.
pub const SEAL_JWKS_PATH: &str = "/v1/seal/jwks";

/// Answers the document an edge pins: the issuer's JWKS with its `iss`.
#[async_trait]
pub trait ControllerKeys: Send + Sync {
    async fn document(&self) -> anyhow::Result<String>;
}

/// The keys core publishes at the SEAL issuer's origin, read again once they
/// are [`JWKS_CACHE_TTL`] old, and [`JWKS_REFRESH_INTERVAL`] after a read that
/// failed. There is no older copy to fall back to: an edge that pinned a wrong
/// key would refuse every command.
pub struct PublishedControllerKeys {
    issuer: String,
    source: Arc<dyn JwksSource>,
    read: tokio::sync::Mutex<Option<(Instant, Result<String, String>)>>,
}

impl PublishedControllerKeys {
    /// `issuer` is the SEAL issuer as core names it: its public origin.
    pub fn new(issuer: String, source: Arc<dyn JwksSource>) -> Self {
        Self {
            issuer,
            source,
            read: tokio::sync::Mutex::new(None),
        }
    }

    async fn fetch(&self) -> anyhow::Result<String> {
        let url = format!("{}{SEAL_JWKS_PATH}", self.issuer.trim_end_matches('/'));
        let body = self.source.fetch(&url).await?;
        if !parse_jwks(&body)?
            .iter()
            .any(|key| key.key_type == IssuerKeyType::Rsa)
        {
            anyhow::bail!(
                "{} publishes no key that verifies a command",
                sanitize_url(&url)
            );
        }
        let published: serde_json::Value = serde_json::from_slice(&body)?;
        Ok(serde_json::json!({ "iss": self.issuer, "keys": published["keys"] }).to_string())
    }
}

#[async_trait]
impl ControllerKeys for PublishedControllerKeys {
    async fn document(&self) -> anyhow::Result<String> {
        let mut read = self.read.lock().await;
        let fresh = |(at, answer): &&(Instant, Result<String, String>)| {
            at.elapsed()
                < match answer {
                    Ok(_) => JWKS_CACHE_TTL,
                    Err(_) => JWKS_REFRESH_INTERVAL,
                }
        };
        let answer = match read.as_ref().filter(fresh) {
            Some((_, answer)) => answer.clone(),
            None => {
                let answer = self.fetch().await.map_err(|e| format!("{e:#}"));
                *read = Some((Instant::now(), answer.clone()));
                answer
            }
        };
        answer.map_err(anyhow::Error::msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::node_config::SealConfig;
    use crate::infrastructure::aegis_cluster_proto::{InvokeToolCommand, SealEnvelope};
    use crate::infrastructure::edge::command_seal::{self, verify_command, EdgeCommandSigner};
    use crate::infrastructure::seal::signature::SecurityTokenIssuer;
    use crate::infrastructure::workload_identity_jwks::JwksFetchError;
    use std::sync::Mutex;

    const ISSUER: &str = "https://api.example.test";

    /// Answers `body`, or a failure, and keeps what was asked for.
    struct Published {
        body: Option<Vec<u8>>,
        asked: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl JwksSource for Published {
        async fn fetch(&self, url: &str) -> Result<Vec<u8>, JwksFetchError> {
            self.asked.lock().unwrap().push(url.to_string());
            self.body.clone().ok_or(JwksFetchError::Status(503))
        }
    }

    fn relay(body: Option<Vec<u8>>) -> (PublishedControllerKeys, Arc<Published>) {
        let asked = Mutex::new(vec![]);
        let source = Arc::new(Published { body, asked });
        (
            PublishedControllerKeys::new(ISSUER.into(), source.clone()),
            source,
        )
    }

    #[tokio::test]
    async fn an_edge_that_enrols_at_a_relay_verifies_what_core_seals() {
        let pem = command_seal::tests::pem();
        let issuer = SecurityTokenIssuer::new(&pem, ISSUER, &SealConfig::default()).unwrap();
        let published = serde_json::to_vec(&issuer.jwks()).unwrap();
        let mut command = InvokeToolCommand {
            command_id: uuid::Uuid::from_u128(1).to_string(),
            security_context_name: "host-admin".into(),
            seal_envelope: Some(SealEnvelope::default()),
            tool_name: "host.facts".into(),
            args: None,
            deadline: None,
        };
        EdgeCommandSigner::new(Arc::new(issuer))
            .seal(&mut command, "n-1")
            .unwrap();

        let (keys, source) = relay(Some(published));
        let pinned = keys.document().await.unwrap();
        assert!(verify_command(Some(&pinned), "n-1", &command).is_ok());
        assert_eq!(keys.document().await.unwrap(), pinned);
        assert_eq!(
            *source.asked.lock().unwrap(),
            vec!["https://api.example.test/v1/seal/jwks".to_string()]
        );
    }

    #[tokio::test]
    async fn no_keys_are_answered_when_core_publishes_none() {
        for body in [
            None,
            Some(b"{\"keys\":[]}".to_vec()),
            Some(b"<html>".to_vec()),
        ] {
            assert!(relay(body).0.document().await.is_err());
        }
    }

    #[tokio::test]
    async fn a_failed_read_is_not_tried_again_at_once() {
        let (keys, source) = relay(None);
        assert!(keys.document().await.is_err());
        assert!(keys.document().await.is_err());
        assert_eq!(source.asked.lock().unwrap().len(), 1);
    }
}
