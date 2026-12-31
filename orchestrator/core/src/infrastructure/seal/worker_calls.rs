// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The orchestrator's SEAL envelope on its calls to the temporal worker's
//! HTTP API (zaru ITEM-1463; Jeshua Q-32, "These should be SEALed"; AEGIS
//! ADR-167 D2 and its Update of 2026-12-20, "D2 as built").
//!
//! The orchestrator is the SEAL issuer, so it needs no attestation for its
//! own calls: [`WorkerCallSigner`] holds an Ed25519 key made in this process
//! and, for each call, issues itself a service token of role
//! [`ORCHESTRATOR_ROLE`] for the audience [`TEMPORAL_WORKER_AUDIENCE`],
//! bound to that key (`cnf.jkt`), and signs the call's envelope with it:
//! `method` the HTTP verb, `path_or_rpc` the path with its query, the
//! payload digest over the body bytes exactly as sent. The worker verifies
//! it against the issuer's JWKS (`GET /v1/seal/jwks`) with the shared
//! seal-protocol verifier. A token per call gives every envelope its own
//! `jti`, so two identical calls in one second are never each other's
//! replay. The key never leaves the process.

use std::sync::{Arc, RwLock};

use ed25519_dalek::SigningKey;
use rand_core::RngCore as _;
use seal_protocol::{
    ed25519_thumbprint, Audience, Confirmation, ServiceClaims, ServiceEnvelope, SignedRequest,
    SERVICE_TOKEN_TYP,
};

use super::service::{unix_now, Clock};
use super::signature::SecurityTokenIssuer;

/// The temporal worker's name in a service token's `aud`.
pub const TEMPORAL_WORKER_AUDIENCE: &str = "temporal-worker";

/// The role the orchestrator signs its own calls as.
pub const ORCHESTRATOR_ROLE: &str = "orchestrator";

/// How long the token of one call lives: the call is signed just before it
/// is sent, and the worker refuses an envelope older than 30 s anyway.
const WORKER_CALL_TOKEN_TTL_SECONDS: i64 = 120;

/// Signs the orchestrator's calls to the temporal worker.
pub struct WorkerCallSigner {
    issuer: Arc<SecurityTokenIssuer>,
    key: SigningKey,
    instance: String,
    clock: Clock,
}

impl WorkerCallSigner {
    /// A signer with a new key, issuing through `issuer`.
    pub fn new(issuer: Arc<SecurityTokenIssuer>) -> Self {
        let mut seed = [0u8; 32];
        rand_core::OsRng.fill_bytes(&mut seed);
        Self {
            issuer,
            key: SigningKey::from_bytes(&seed),
            instance: uuid::Uuid::new_v4().simple().to_string(),
            clock: Arc::new(unix_now),
        }
    }

    /// Read the time from `clock` instead of the system's.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The `Seal-Envelope` header value for one call: `method`, the path
    /// with its query as the worker receives it, and the body bytes as sent.
    pub async fn envelope(
        &self,
        method: &str,
        path_and_query: &str,
        body: &[u8],
    ) -> anyhow::Result<String> {
        let now = (self.clock)();
        let claims = ServiceClaims {
            iss: self.issuer.issuer().to_string(),
            sub: format!("svc:{ORCHESTRATOR_ROLE}/{}", self.instance),
            aud: Audience::One(TEMPORAL_WORKER_AUDIENCE.to_string()),
            role: ORCHESTRATOR_ROLE.to_string(),
            cnf: Confirmation {
                jkt: ed25519_thumbprint(&self.key.verifying_key().to_bytes()),
            },
            tid: None,
            iat: now,
            exp: now + WORKER_CALL_TOKEN_TTL_SECONDS,
            jti: uuid::Uuid::new_v4().to_string(),
        };
        let token = self.issuer.sign_typed(SERVICE_TOKEN_TYP, &claims).await?;
        let envelope = ServiceEnvelope::sign(
            &self.key,
            SignedRequest {
                security_token: &token,
                act_token: None,
                method,
                path_or_rpc: path_and_query,
                body,
            },
            now,
        )
        .map_err(|e| anyhow::anyhow!("the worker call's SEAL envelope could not be signed: {e}"))?;
        Ok(envelope.to_header())
    }
}

/// Where the temporal client finds its signer. The client is made before
/// the SEAL issuer, so the slot is filled once the issuer exists; until
/// then a call to the worker is refused, never sent unsigned.
#[derive(Clone, Default)]
pub struct WorkerCallSignerSlot(Arc<RwLock<Option<Arc<WorkerCallSigner>>>>);

impl WorkerCallSignerSlot {
    /// Put `signer` in place.
    pub fn set(&self, signer: WorkerCallSigner) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(signer));
    }

    /// The signer, once it is in place.
    pub fn get(&self) -> Option<Arc<WorkerCallSigner>> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}
