// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether this node's own OpenBao answers and is unlocked (ADR-152 D9.2,
//! aegis-architecture ITEM-362). Each node runs its own, so one that is
//! locked after a restart is a fault of that node alone. The health address
//! needs no token, so an expired one is not taken for a lost store.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;

use crate::domain::node_config::SecretBackendConfig;

const ASK_EVERY: Duration = Duration::from_secs(5);
const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// Asks the store's health address and keeps the last answer.
pub struct SecretStoreWatch {
    health: String,
    client: reqwest::Client,
    answers: Arc<AtomicBool>,
}

impl SecretStoreWatch {
    pub fn new(config: &SecretBackendConfig) -> anyhow::Result<Self> {
        let mut client = reqwest::Client::builder().timeout(ANSWER_WITHIN);
        if let Some(path) = &config.tls.ca_cert {
            let pem = std::fs::read(path)
                .with_context(|| format!("read the secret store's CA certificate {path}"))?;
            client = client.add_root_certificate(
                reqwest::Certificate::from_pem(&pem)
                    .with_context(|| format!("the CA certificate {path} is no PEM"))?,
            );
        }
        Ok(Self {
            // A standby serves secrets too, and answers 200 when asked so.
            health: format!(
                "{}/v1/sys/health?standbyok=true&perfstandbyok=true",
                config.address.expose().trim_end_matches('/')
            ),
            client: client.build().context("the secret store's health client")?,
            answers: Arc::new(AtomicBool::new(false)),
        })
    }

    /// The last answer; false before the first.
    pub fn answers(&self) -> Arc<AtomicBool> {
        self.answers.clone()
    }

    /// Ask once: an unlocked store answers 200, a locked one 503.
    pub async fn ask(&self) {
        let answer = self.client.get(&self.health).send().await;
        let answers = matches!(&answer, Ok(response) if response.status().is_success());
        if self.answers.swap(answers, Ordering::Relaxed) == answers {
            return;
        }
        if answers {
            tracing::info!("This node's secret store answers and is unlocked");
        } else {
            let reason = match answer {
                Ok(response) => format!("it answers {}", response.status()),
                Err(e) => e.without_url().to_string(),
            };
            tracing::error!(reason, "This node's secret store is locked or silent");
        }
    }

    /// Ask every five seconds for the life of the process.
    pub fn spawn(self) -> Arc<AtomicBool> {
        let answers = self.answers();
        tokio::spawn(async move {
            loop {
                self.ask().await;
                tokio::time::sleep(ASK_EVERY).await;
            }
        });
        answers
    }
}
