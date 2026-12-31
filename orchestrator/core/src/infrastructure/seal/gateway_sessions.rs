// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

//! The SEAL gateway's sessions, sent until the gateway has them (zaru
//! ITEM-1795).
//!
//! A run's session, with the volumes the gateway may mount for it, is posted
//! before its container starts (ADR-088 §A8). A gateway that is away at that
//! moment would never learn it, and one that lost its store would forget it.
//! So this client keeps each session it is given until the session expires:
//! one the gateway has not taken is sent again, and one the gateway no longer
//! knows is sent anew. A session the gateway has ended is let go, never sent
//! again: sending it would undo a revocation.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use tokio::sync::Notify;

use crate::application::ports::{SealGatewayClient, SealSessionCreateRequest};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// How long a call may hold up what waits for it: a run's start among others.
const CALL_LIMIT: Duration = Duration::from_secs(5);
/// How often the gateway is asked whether it still knows the sessions.
const ROUND_EVERY: Duration = Duration::from_secs(30);

/// What the gateway says of one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewaySessionState {
    /// It knows no such session.
    Unknown,
    Active,
    /// It has the session as revoked or expired.
    Ended,
}

/// A gateway that can be asked for a session, besides being sent one.
#[async_trait::async_trait]
pub trait AskableSealGateway: SealGatewayClient {
    async fn session_state(&self, execution_id: &str) -> Result<GatewaySessionState, BoxError>;
}

struct Kept {
    request: SealSessionCreateRequest,
    expires_at: DateTime<Utc>,
    /// The gateway answered that it saved this very request.
    taken: bool,
    /// Tells a request from a later one for the same execution.
    version: u64,
}

/// A [`SealGatewayClient`] that keeps what it sends. [`Self::run`] must be
/// running for anything to be sent again.
pub struct KeptGatewaySessions {
    gateway: Arc<dyn AskableSealGateway>,
    kept: Mutex<HashMap<String, Kept>>,
    untaken: Notify,
}

impl KeptGatewaySessions {
    pub fn new(gateway: Arc<dyn AskableSealGateway>) -> Self {
        Self {
            gateway,
            kept: Mutex::new(HashMap::new()),
            untaken: Notify::new(),
        }
    }

    /// Keep the gateway told, until the process ends: every 30 seconds, and
    /// after 1, 2, 4 and so on up to 30 while a session waits to be taken.
    pub async fn run(self: Arc<Self>) {
        let mut wait = Duration::from_secs(1);
        loop {
            if self.any_untaken() {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(ROUND_EVERY);
            } else {
                wait = Duration::from_secs(1);
                tokio::select! {
                    _ = tokio::time::sleep(ROUND_EVERY) => {}
                    _ = self.untaken.notified() => continue,
                }
            }
            self.round().await;
        }
    }

    /// One pass over the kept sessions. It stops at the first call the
    /// gateway does not answer, and the next pass starts over.
    pub async fn round(&self) {
        let now = Utc::now();
        let sessions: Vec<String> = {
            let mut kept = self.kept.lock();
            kept.retain(|_, session| session.expires_at > now);
            kept.keys().cloned().collect()
        };
        for execution_id in sessions {
            let state = match within(self.gateway.session_state(&execution_id)).await {
                Ok(state) => state,
                Err(e) => {
                    tracing::warn!(error = %e, "The SEAL gateway does not answer; its sessions are sent again later");
                    return;
                }
            };
            let taken = self
                .kept
                .lock()
                .get(&execution_id)
                .is_none_or(|session| session.taken);
            match state {
                GatewaySessionState::Ended => {
                    self.kept.lock().remove(&execution_id);
                }
                GatewaySessionState::Active if taken => {}
                GatewaySessionState::Active | GatewaySessionState::Unknown => {
                    if let Err(e) = self.send(&execution_id).await {
                        tracing::warn!(execution_id = %execution_id, error = %e, "The SEAL gateway did not take a session; it is sent again later");
                        return;
                    }
                    tracing::info!(execution_id = %execution_id, "The SEAL gateway was told a session it did not have");
                }
            }
        }
    }

    fn any_untaken(&self) -> bool {
        self.kept.lock().values().any(|session| !session.taken)
    }

    /// Send the session as it is kept now.
    async fn send(&self, execution_id: &str) -> Result<(), BoxError> {
        let Some((request, version)) = self
            .kept
            .lock()
            .get(execution_id)
            .map(|session| (session.request.clone(), session.version))
        else {
            return Ok(());
        };
        let sent = within(self.gateway.create_session(request)).await;
        if let Some(session) = self.kept.lock().get_mut(execution_id) {
            if session.version == version {
                session.taken = sent.is_ok();
            }
        }
        sent
    }
}

#[async_trait::async_trait]
impl SealGatewayClient for KeptGatewaySessions {
    /// Let the session go, so that it is not sent again, and end the
    /// gateway's.
    async fn end_session(&self, execution_id: &str) -> Result<(), BoxError> {
        self.kept.lock().remove(execution_id);
        within(self.gateway.end_session(execution_id)).await
    }

    /// Keep the session, and send it once. An error means only that the
    /// gateway has not taken it yet.
    async fn create_session(&self, mut request: SealSessionCreateRequest) -> Result<(), BoxError> {
        let execution_id = request.execution_id.clone();
        let expires_at = DateTime::parse_from_rfc3339(&request.expires_at)?.with_timezone(&Utc);
        {
            let mut kept = self.kept.lock();
            let before = kept.get(&execution_id);
            // The agent's own attestation does not know the run's volumes.
            if request.volumes.is_none() {
                request.volumes = before.and_then(|session| session.request.volumes.clone());
            }
            let version = before.map_or(0, |session| session.version + 1);
            kept.insert(
                execution_id.clone(),
                Kept {
                    request,
                    expires_at,
                    taken: false,
                    version,
                },
            );
        }
        let sent = self.send(&execution_id).await;
        if sent.is_err() {
            self.untaken.notify_one();
        }
        sent
    }
}

/// `call`'s answer, or an error once it has taken [`CALL_LIMIT`].
async fn within<T>(call: impl Future<Output = Result<T, BoxError>>) -> Result<T, BoxError> {
    match tokio::time::timeout(CALL_LIMIT, call).await {
        Ok(answer) => answer,
        Err(_) => Err("the SEAL gateway did not answer in 5 seconds".into()),
    }
}
