// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §C — atomic dual-signature key rotation.
//!
//! Verifies:
//!   1. Outer envelope (proves possession of OLD key).
//!   2. Signature of new public key over deterministic challenge:
//!      `sha256("aegis-edge-rotate" || node_id || new_public_key || nonce)`
//!      using the NEW key.
//!
//! Refuses a revoked edge and a blacklisted presented token; then, in one
//! write, updates `edge_daemons.public_key` and blacklists the presented
//! NodeSecurityToken until it expires, and issues a new one bound to the new
//! key. The live stream is kept (DEC-117 clause 6, CLAUSE-935).

use anyhow::{anyhow, Result};
use chrono::{Duration as ChronoDuration, Utc};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use prost::Message;
use sha2::{Digest, Sha256};
use std::sync::Arc;

use crate::application::cluster::node_token::NODE_TOKEN_TTL;
use crate::application::cluster::refusal::refused;
use crate::domain::edge::{EdgeDaemonRepository, EdgeStatus};
use crate::domain::secrets::SecretStore;
use crate::domain::shared_kernel::NodeId;
use crate::infrastructure::aegis_cluster_proto::{
    RotateEdgeKeyInner, RotateEdgeKeyRequest, RotateEdgeKeyResponse,
};
use crate::infrastructure::cluster::node_envelope::{
    node_token_id, EnvelopeError, NodeTokenVerifier,
};

/// Default `exp - iat` for minted NodeSecurityTokens (seconds). Callers that
/// want non-default behaviour use [`RotateEdgeKeyService::new`]; most use
/// [`RotateEdgeKeyService::with_default_ttl`].
pub const DEFAULT_TOKEN_TTL_SECONDS: i64 = 3600;

pub struct RotateEdgeKeyService {
    edge_repo: Arc<dyn EdgeDaemonRepository>,
    secret_store: Arc<dyn SecretStore>,
    signing_key_path: String,
    overlap_seconds: i64,
    token_ttl_seconds: i64,
}

impl RotateEdgeKeyService {
    pub fn new(
        edge_repo: Arc<dyn EdgeDaemonRepository>,
        secret_store: Arc<dyn SecretStore>,
        signing_key_path: String,
        token_ttl_seconds: i64,
    ) -> Self {
        Self {
            edge_repo,
            secret_store,
            signing_key_path,
            overlap_seconds: 60,
            token_ttl_seconds,
        }
    }

    /// Construct with the canonical [`DEFAULT_TOKEN_TTL_SECONDS`] TTL.
    pub fn with_default_ttl(
        edge_repo: Arc<dyn EdgeDaemonRepository>,
        secret_store: Arc<dyn SecretStore>,
        signing_key_path: String,
    ) -> Self {
        Self::new(
            edge_repo,
            secret_store,
            signing_key_path,
            DEFAULT_TOKEN_TTL_SECONDS,
        )
    }

    pub fn rotation_challenge(node_id: &NodeId, new_public_key: &[u8], nonce: &[u8]) -> Vec<u8> {
        let mut h = Sha256::new();
        h.update(b"aegis-edge-rotate");
        h.update(node_id.0.as_bytes());
        h.update(new_public_key);
        h.update(nonce);
        h.finalize().to_vec()
    }

    pub async fn rotate(&self, req: RotateEdgeKeyRequest) -> Result<RotateEdgeKeyResponse> {
        let envelope = req
            .current_envelope
            .ok_or_else(|| refused("missing current envelope"))?;
        let inner: RotateEdgeKeyInner = RotateEdgeKeyInner::decode(envelope.payload.as_ref())
            .map_err(|e| refused(format!("decode inner: {e}")))?;
        let node_id = NodeId(
            uuid::Uuid::parse_str(&inner.node_id)
                .map_err(|e| refused(format!("invalid node_id: {e}")))?,
        );
        if inner.new_public_key != req.new_public_key {
            return Err(refused("inner.new_public_key != request.new_public_key"));
        }
        if inner.new_public_key.len() != 32 {
            return Err(refused("new_public_key must be 32 bytes"));
        }

        // Old-key signature: verify envelope.signature over envelope.payload using
        // the EdgeDaemon's currently-stored public_key.
        let edge = self
            .edge_repo
            .get(&node_id)
            .await?
            .ok_or_else(|| refused(format!("unknown edge {node_id}")))?;
        // ADR-117 §C: a revoked edge, or a token already blacklisted, cannot
        // rotate.
        if self.edge_repo.edge_status(&node_id).await? != Some(EdgeStatus::Enrolled) {
            return Err(refused(format!("edge {node_id} is revoked")));
        }
        // The token a rotation presents is the one it replaces, blacklisted
        // with the new key (CLAUSE-935). A daemon built before ITEM-318
        // presents none: an empty token names no token, and blacklisting its
        // digest, which every such rotation shares, would refuse every later
        // rotation of every edge.
        let old_token_id = if envelope.node_security_token.is_empty() {
            None
        } else {
            Some(node_token_id(&envelope.node_security_token))
        };
        if let Some(token_id) = &old_token_id {
            if self
                .edge_repo
                .is_token_blacklisted(&node_id, token_id)
                .await?
            {
                return Err(refused("the presented node security token is revoked"));
            }
        }
        let old_pk_bytes: [u8; 32] = edge
            .public_key
            .clone()
            .try_into()
            .map_err(|_| anyhow!("stored public_key not 32 bytes"))?;
        let old_pk = VerifyingKey::from_bytes(&old_pk_bytes)
            .map_err(|e| anyhow!("invalid stored public_key: {e}"))?;
        let old_sig = Signature::from_slice(&envelope.signature)
            .map_err(|e| refused(format!("invalid old-key signature: {e}")))?;
        old_pk
            .verify(&envelope.payload, &old_sig)
            .map_err(|_| refused("old-key signature invalid"))?;

        // New-key signature: verify signature_with_new_key over the deterministic
        // rotation challenge.
        let new_pk_bytes: [u8; 32] = inner
            .new_public_key
            .clone()
            .try_into()
            .map_err(|_| refused("new_public_key not 32 bytes"))?;
        // Same-key rotations are intentionally permitted: this is the
        // degenerate case used by `aegis edge token refresh` (T5), where the
        // daemon re-attests with its existing keypair to obtain a fresh
        // NodeSecurityToken without rolling the underlying Ed25519 identity.
        // Dual-signature semantics still hold — the outer envelope proves
        // possession of the (single) private key, and `signature_with_new_key`
        // proves the same possession over the deterministic challenge.
        let new_pk = VerifyingKey::from_bytes(&new_pk_bytes)
            .map_err(|e| refused(format!("invalid new public_key: {e}")))?;
        let challenge = Self::rotation_challenge(&node_id, &inner.new_public_key, &inner.nonce);
        let new_sig = Signature::from_slice(&req.signature_with_new_key)
            .map_err(|e| refused(format!("invalid new-key signature: {e}")))?;
        new_pk
            .verify(&challenge, &new_sig)
            .map_err(|_| refused("new-key signature invalid"))?;

        // Asked only once both key signatures verified: the presented token
        // is signed by the cluster's Transit key for this edge, in its
        // tenant, expired or not (a refresh may renew an expired token).
        if old_token_id.is_some() {
            let verifier =
                NodeTokenVerifier::new(self.secret_store.clone(), self.signing_key_path.clone());
            let presented = verifier
                .verify_signature(&envelope.node_security_token)
                .await
                .map_err(|e| match e {
                    EnvelopeError::Unavailable(_) => anyhow::Error::from(e),
                    e => refused(format!("the presented node security token: {e}")),
                })?;
            if presented.node_id != node_id {
                return Err(refused(
                    "the presented node security token is another edge's",
                ));
            }
            let tenant = presented.tenant_id.as_deref();
            if tenant.is_some_and(|tid| tid != edge.tenant_id.as_str()) {
                return Err(refused(
                    "the presented node security token is another tenant's",
                ));
            }
        }

        // One write: the key alone (the daemon refreshes its token as it
        // connects, and its Hello may have stored new capabilities since
        // `edge` was read) and the presented token's blacklist entry, kept
        // until that token expires. Its lifetime is at most the longer of the
        // two minting TTLs.
        let old_token_until = Utc::now()
            + std::cmp::max(
                NODE_TOKEN_TTL,
                ChronoDuration::seconds(self.token_ttl_seconds),
            );
        self.edge_repo
            .rotate_key(
                &node_id,
                &edge.public_key,
                &inner.new_public_key,
                old_token_id.as_deref().unwrap_or(""),
                old_token_until,
            )
            .await?;

        // Issue replacement NodeSecurityToken via the existing minting path.
        // For the application-layer skeleton we delegate to a thin helper that
        // returns the new bearer string.
        let exp = (Utc::now() + ChronoDuration::seconds(self.token_ttl_seconds)).timestamp();
        let token = mint_node_security_token(
            &self.secret_store,
            &self.signing_key_path,
            &node_id,
            &edge.tenant_id,
            exp,
        )
        .await?;
        let overlap_until = Utc::now() + ChronoDuration::seconds(self.overlap_seconds);

        Ok(RotateEdgeKeyResponse {
            node_security_token: token,
            expires_at: Some(prost_types::Timestamp {
                seconds: exp,
                nanos: 0,
            }),
            overlap_until: Some(prost_types::Timestamp {
                seconds: overlap_until.timestamp(),
                nanos: 0,
            }),
        })
    }
}

async fn mint_node_security_token(
    secret_store: &Arc<dyn SecretStore>,
    signing_key_path: &str,
    node_id: &NodeId,
    tenant_id: &crate::domain::shared_kernel::TenantId,
    exp: i64,
) -> Result<String> {
    let claims = serde_json::json!({
        "sub": node_id.0.to_string(),
        "role": "edge",
        "tid": tenant_id.as_str(),
        "iat": Utc::now().timestamp(),
        "exp": exp,
    });
    crate::application::cluster::node_token::NodeTokenIssuer::new(
        secret_store.clone(),
        signing_key_path.to_string(),
    )
    .issue(&claims)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::cluster::NodePeerStatus;
    use crate::domain::edge::{EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeStatus};
    use crate::domain::secrets::{SecretStore, SecretsError};
    use crate::domain::shared_kernel::TenantId;
    use crate::infrastructure::aegis_cluster_proto::SealNodeEnvelope;
    use async_trait::async_trait;
    use base64::Engine;
    use ed25519_dalek::{Signer, SigningKey};
    use prost::Message;
    use std::collections::HashMap;
    use tokio::sync::Mutex;

    #[test]
    fn rotation_challenge_is_deterministic() {
        let n = NodeId(uuid::Uuid::nil());
        let pk = [0u8; 32];
        let nonce = [1u8; 32];
        let a = RotateEdgeKeyService::rotation_challenge(&n, &pk, &nonce);
        let b = RotateEdgeKeyService::rotation_challenge(&n, &pk, &nonce);
        assert_eq!(a, b);
    }

    #[derive(Default)]
    struct StubRepo {
        edges: Mutex<HashMap<NodeId, EdgeDaemon>>,
        /// Capabilities a Hello persists right after the next `get`: the
        /// daemon's Hello racing its own token refresh at start.
        hello_after_get: Mutex<Option<EdgeCapabilities>>,
        /// Token ids blacklisted, and the edges revoked (DEC-117 clauses 4, 6).
        blacklisted: Mutex<std::collections::HashSet<String>>,
        revoked: Mutex<std::collections::HashSet<NodeId>>,
    }

    #[async_trait]
    impl crate::domain::edge::EdgeDaemonRepository for StubRepo {
        async fn upsert(&self, edge: &EdgeDaemon) -> anyhow::Result<()> {
            self.edges.lock().await.insert(edge.node_id, edge.clone());
            Ok(())
        }
        async fn get(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeDaemon>> {
            let mut edges = self.edges.lock().await;
            let read = edges.get(node_id).cloned();
            if let Some(caps) = self.hello_after_get.lock().await.take() {
                if let Some(e) = edges.get_mut(node_id) {
                    e.capabilities = caps;
                }
            }
            Ok(read)
        }
        async fn list_by_tenant(&self, _t: &TenantId) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(vec![])
        }
        async fn list_all(&self) -> anyhow::Result<Vec<EdgeDaemon>> {
            Ok(self.edges.lock().await.values().cloned().collect())
        }
        async fn update_status(&self, _: &NodeId, _: NodePeerStatus) -> anyhow::Result<()> {
            Ok(())
        }
        async fn record_heartbeat(&self, _: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_tags(&self, _: &NodeId, _: &[String]) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_display_name(&self, _: &NodeId, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_capabilities(
            &self,
            _: &NodeId,
            _: &EdgeCapabilities,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn update_public_key(&self, node_id: &NodeId, key: &[u8]) -> anyhow::Result<()> {
            if let Some(e) = self.edges.lock().await.get_mut(node_id) {
                e.public_key = key.to_vec();
            }
            Ok(())
        }
        async fn delete(&self, _: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn edge_status(&self, node_id: &NodeId) -> anyhow::Result<Option<EdgeStatus>> {
            if self.revoked.lock().await.contains(node_id) {
                return Ok(Some(EdgeStatus::Revoked {
                    at: chrono::Utc::now(),
                }));
            }
            Ok(self
                .edges
                .lock()
                .await
                .get(node_id)
                .map(|_| EdgeStatus::Enrolled))
        }
        async fn revoke(
            &self,
            node_id: &NodeId,
            _: chrono::DateTime<chrono::Utc>,
        ) -> anyhow::Result<()> {
            self.revoked.lock().await.insert(*node_id);
            Ok(())
        }
        async fn rotate_key(
            &self,
            node_id: &NodeId,
            _: &[u8],
            public_key: &[u8],
            old_token_id: &str,
            _: chrono::DateTime<chrono::Utc>,
        ) -> anyhow::Result<()> {
            self.update_public_key(node_id, public_key).await?;
            if !old_token_id.is_empty() {
                self.blacklisted
                    .lock()
                    .await
                    .insert(old_token_id.to_string());
            }
            Ok(())
        }
        async fn is_token_blacklisted(
            &self,
            node_id: &NodeId,
            token_id: &str,
        ) -> anyhow::Result<bool> {
            Ok(self.revoked.lock().await.contains(node_id)
                || self.blacklisted.lock().await.contains(token_id))
        }
    }

    struct StubSecretStore;
    #[async_trait]
    impl SecretStore for StubSecretStore {
        async fn read(
            &self,
            _: &str,
            _: &str,
        ) -> Result<HashMap<String, crate::domain::secrets::SensitiveString>, SecretsError>
        {
            Ok(HashMap::new())
        }
        async fn write(
            &self,
            _: &str,
            _: &str,
            _: HashMap<String, crate::domain::secrets::SensitiveString>,
        ) -> Result<(), SecretsError> {
            Ok(())
        }
        async fn generate_dynamic(
            &self,
            _: &str,
            _: &str,
        ) -> Result<crate::domain::secrets::DomainDynamicSecret, SecretsError> {
            unimplemented!()
        }
        async fn renew_lease(
            &self,
            _: &str,
            _: std::time::Duration,
        ) -> Result<std::time::Duration, SecretsError> {
            Ok(std::time::Duration::from_secs(0))
        }
        async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
            Ok(())
        }
        async fn transit_sign(&self, _key_name: &str, data: &[u8]) -> Result<String, SecretsError> {
            // Return a deterministic fake signature in the format
            // mint_node_security_token expects: "vault:v1:<base64>".
            let sig_b64 = base64::engine::general_purpose::STANDARD.encode(data);
            Ok(format!("vault:v1:{sig_b64}"))
        }
        async fn transit_verify(&self, _: &str, _: &[u8], _: &str) -> Result<bool, SecretsError> {
            Ok(true)
        }
        async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            Ok(String::new())
        }
        async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
            Ok(vec![])
        }
    }

    fn build_request(
        signing_key: &SigningKey,
        new_signing_key: &SigningKey,
        node_id: &NodeId,
    ) -> RotateEdgeKeyRequest {
        let nonce = [7u8; 32].to_vec();
        let new_pub = new_signing_key.verifying_key().to_bytes().to_vec();
        let inner = RotateEdgeKeyInner {
            node_id: node_id.0.to_string(),
            new_public_key: new_pub.clone(),
            nonce: nonce.clone(),
        };
        let mut payload = Vec::new();
        inner.encode(&mut payload).unwrap();
        let outer_sig = signing_key.sign(&payload).to_bytes().to_vec();
        let challenge = RotateEdgeKeyService::rotation_challenge(node_id, &new_pub, &nonce);
        let new_sig = new_signing_key.sign(&challenge).to_bytes().to_vec();
        RotateEdgeKeyRequest {
            current_envelope: Some(SealNodeEnvelope {
                node_security_token: String::new(),
                signature: outer_sig,
                payload,
                // RotateEdgeKey is proven by the old key over its own
                // nonce-bearing payload, not by a sealed envelope.
                issued_at_ms: 0,
                nonce: Vec::new(),
            }),
            new_public_key: new_pub,
            signature_with_new_key: new_sig,
        }
    }

    async fn make_service_and_seed(
        signing_key: &SigningKey,
        node_id: NodeId,
    ) -> RotateEdgeKeyService {
        make_service_and_seed_with_ttl(signing_key, node_id, DEFAULT_TOKEN_TTL_SECONDS).await
    }

    async fn make_service_and_seed_with_ttl(
        signing_key: &SigningKey,
        node_id: NodeId,
        token_ttl_seconds: i64,
    ) -> RotateEdgeKeyService {
        let repo = Arc::new(StubRepo::default());
        repo.upsert(&EdgeDaemon {
            node_id,
            tenant_id: TenantId::new("t-test").unwrap(),
            public_key: signing_key.verifying_key().to_bytes().to_vec(),
            capabilities: EdgeCapabilities::default(),
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected {
                since: chrono::Utc::now(),
            },
            last_heartbeat_at: None,
            enrolled_at: chrono::Utc::now(),
            display_name: String::new(),
        })
        .await
        .unwrap();
        RotateEdgeKeyService::new(
            repo,
            Arc::new(StubSecretStore),
            "transit/keys/test".to_string(),
            token_ttl_seconds,
        )
    }

    /// Regression: ADR-117 §"Key & token rotation" — `aegis edge token refresh`
    /// reuses RotateEdgeKey with `new_public_key == current_public_key` (T5).
    /// Prior to this commit the orchestrator rejected same-key rotations,
    /// breaking the refresh path.
    #[tokio::test]
    async fn rotate_accepts_same_key_for_token_refresh() {
        use ed25519_dalek::rand_core::UnwrapErr;
        use getrandom::SysRng;
        let mut rng = UnwrapErr(SysRng);
        let signing_key = SigningKey::generate(&mut rng);
        let node_id = NodeId(uuid::Uuid::new_v4());
        let svc = make_service_and_seed(&signing_key, node_id).await;
        // Same-key: reuse `signing_key` for the "new" key.
        let req = build_request(&signing_key, &signing_key, &node_id);
        let resp = svc.rotate(req).await.expect("same-key rotate must succeed");
        assert!(!resp.node_security_token.is_empty());
        assert!(resp.expires_at.is_some());
    }

    /// The daemon refreshes its token as it connects, so the refresh reads the
    /// edge before the Hello persists what the daemon advertises. The
    /// rotation writes the public key alone: the capabilities the Hello
    /// stored (a hub's `ssh-hub` among them) are kept.
    #[tokio::test]
    async fn a_token_refresh_keeps_the_capabilities_a_racing_hello_stored() {
        use ed25519_dalek::rand_core::UnwrapErr;
        use getrandom::SysRng;
        let mut rng = UnwrapErr(SysRng);
        let signing_key = SigningKey::generate(&mut rng);
        let node_id = NodeId(uuid::Uuid::new_v4());
        let repo = Arc::new(StubRepo::default());
        repo.upsert(&EdgeDaemon {
            node_id,
            tenant_id: TenantId::new("t-test").unwrap(),
            public_key: signing_key.verifying_key().to_bytes().to_vec(),
            capabilities: EdgeCapabilities {
                local_tools: vec!["shell".into()],
                ..EdgeCapabilities::default()
            },
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected {
                since: chrono::Utc::now(),
            },
            last_heartbeat_at: None,
            enrolled_at: chrono::Utc::now(),
            display_name: String::new(),
        })
        .await
        .unwrap();
        *repo.hello_after_get.lock().await = Some(EdgeCapabilities {
            local_tools: vec!["shell".into(), "ssh-hub".into()],
            ..EdgeCapabilities::default()
        });
        let svc = RotateEdgeKeyService::new(
            repo.clone(),
            Arc::new(StubSecretStore),
            "transit/keys/test".to_string(),
            DEFAULT_TOKEN_TTL_SECONDS,
        );

        svc.rotate(build_request(&signing_key, &signing_key, &node_id))
            .await
            .expect("the refresh succeeds");

        let stored = repo.get(&node_id).await.unwrap().unwrap();
        assert_eq!(
            stored.capabilities.local_tools,
            vec!["shell".to_string(), "ssh-hub".to_string()],
            "the refresh must not write back the capabilities it read"
        );
        assert_eq!(
            stored.public_key,
            signing_key.verifying_key().to_bytes().to_vec()
        );
    }

    /// Stub that returns a caller-controlled malformed transit_sign payload.
    struct MalformedSecretStore {
        raw: &'static str,
    }
    #[async_trait]
    impl SecretStore for MalformedSecretStore {
        async fn read(
            &self,
            _: &str,
            _: &str,
        ) -> Result<HashMap<String, crate::domain::secrets::SensitiveString>, SecretsError>
        {
            Ok(HashMap::new())
        }
        async fn write(
            &self,
            _: &str,
            _: &str,
            _: HashMap<String, crate::domain::secrets::SensitiveString>,
        ) -> Result<(), SecretsError> {
            Ok(())
        }
        async fn generate_dynamic(
            &self,
            _: &str,
            _: &str,
        ) -> Result<crate::domain::secrets::DomainDynamicSecret, SecretsError> {
            unimplemented!()
        }
        async fn renew_lease(
            &self,
            _: &str,
            _: std::time::Duration,
        ) -> Result<std::time::Duration, SecretsError> {
            Ok(std::time::Duration::from_secs(0))
        }
        async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
            Ok(())
        }
        async fn transit_sign(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            Ok(self.raw.to_string())
        }
        async fn transit_verify(&self, _: &str, _: &[u8], _: &str) -> Result<bool, SecretsError> {
            Ok(true)
        }
        async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            Ok(String::new())
        }
        async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
            Ok(vec![])
        }
    }

    /// Regression: ADR-117 audit pass 3 SEV-2-C — malformed transit_sign output
    /// must surface a typed error, NOT silently base64-decode garbage. Prior
    /// code used `rsplit_once(':').unwrap_or(&raw)` and would proceed to
    /// decode `"justbase64"` as a valid JWT signature.
    #[tokio::test]
    async fn rotate_rejects_malformed_transit_signature() {
        use ed25519_dalek::rand_core::UnwrapErr;
        use getrandom::SysRng;
        let mut rng = UnwrapErr(SysRng);
        for malformed in ["justbase64", "vault::abc", "vault:notv:abc", "vault:v1:"] {
            let signing_key = SigningKey::generate(&mut rng);
            let node_id = NodeId(uuid::Uuid::new_v4());
            // Seed an edge directly so we can swap in the malformed store.
            let repo = Arc::new(StubRepo::default());
            repo.upsert(&EdgeDaemon {
                node_id,
                tenant_id: TenantId::new("t-test").unwrap(),
                public_key: signing_key.verifying_key().to_bytes().to_vec(),
                capabilities: EdgeCapabilities::default(),
                status: NodePeerStatus::Active,
                connection: EdgeConnectionState::Disconnected {
                    since: chrono::Utc::now(),
                },
                last_heartbeat_at: None,
                enrolled_at: chrono::Utc::now(),
                display_name: String::new(),
            })
            .await
            .unwrap();
            let svc = RotateEdgeKeyService::with_default_ttl(
                repo,
                Arc::new(MalformedSecretStore { raw: malformed }),
                "transit/keys/test".to_string(),
            );
            let req = build_request(&signing_key, &signing_key, &node_id);
            let err = svc
                .rotate(req)
                .await
                .expect_err(&format!("expected error for malformed input {malformed:?}"));
            let msg = format!("{err}");
            assert!(
                msg.contains("transit_sign parse")
                    || msg.contains("unexpected transit_sign format"),
                "unexpected error for {malformed:?}: {msg}"
            );
            let refusal = err.downcast_ref::<crate::domain::for_people::ForPeople>();
            assert!(refusal.is_none(), "a fault of ours is no refusal: {msg}");
        }
    }

    #[tokio::test]
    async fn an_edge_that_is_not_known_is_told_so() {
        use ed25519_dalek::rand_core::UnwrapErr;
        use getrandom::SysRng;
        let key = SigningKey::generate(&mut UnwrapErr(SysRng));
        let svc = make_service_and_seed(&key, NodeId(uuid::Uuid::new_v4())).await;
        let another = NodeId(uuid::Uuid::new_v4());
        let Err(error) = svc.rotate(build_request(&key, &key, &another)).await else {
            panic!("there is no such edge");
        };
        let refusal = error.downcast_ref::<crate::domain::for_people::ForPeople>();
        let told = refusal.map_or("", |refusal| refusal.0.as_str());
        assert!(told.contains("unknown edge"), "{error}");
    }

    /// Regression: ADR-117 audit pass 3 SEV-2-B — token TTL must be configurable
    /// (was hardcoded `Duration::hours(1)`). Constructing the service with a
    /// 30-second TTL must produce a JWT whose `exp - iat` is ~30s, not 3600s.
    #[tokio::test]
    async fn rotate_honours_configured_token_ttl() {
        use ed25519_dalek::rand_core::UnwrapErr;
        use getrandom::SysRng;
        let mut rng = UnwrapErr(SysRng);
        let signing_key = SigningKey::generate(&mut rng);
        let node_id = NodeId(uuid::Uuid::new_v4());
        let svc = make_service_and_seed_with_ttl(&signing_key, node_id, 30).await;
        let req = build_request(&signing_key, &signing_key, &node_id);
        let resp = svc.rotate(req).await.expect("rotate must succeed");

        // Decode JWT claims segment.
        let token = resp.node_security_token;
        let mut parts = token.split('.');
        let _h = parts.next().expect("header");
        let claims_b64 = parts.next().expect("claims");
        let claims_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(claims_b64)
            .expect("base64 decode claims");
        let claims: serde_json::Value =
            serde_json::from_slice(&claims_bytes).expect("parse claims");
        let iat = claims.get("iat").and_then(|v| v.as_i64()).expect("iat");
        let exp = claims.get("exp").and_then(|v| v.as_i64()).expect("exp");
        let delta = exp - iat;
        // Allow small slack (clock granularity / wall-clock between reads).
        assert!(
            (25..=35).contains(&delta),
            "exp-iat={delta} expected ~30s for ttl=30; service ignored configured TTL"
        );
    }

    /// DEC-117 clause 6 (CLAUSE-935): a rotation blacklists the token it was
    /// presented with in the same write as the new key. A rotation presented
    /// with a blacklisted token, or for a revoked edge, is refused.
    #[tokio::test]
    async fn a_rotation_blacklists_its_old_token_and_a_revoked_one_cannot_rotate() {
        use ed25519_dalek::rand_core::UnwrapErr;
        use getrandom::SysRng;
        let mut rng = UnwrapErr(SysRng);
        let old_key = SigningKey::generate(&mut rng);
        let new_key = SigningKey::generate(&mut rng);
        let node_id = NodeId(uuid::Uuid::new_v4());
        let repo = Arc::new(StubRepo::default());
        repo.upsert(&EdgeDaemon {
            node_id,
            tenant_id: TenantId::new("t-test").unwrap(),
            public_key: old_key.verifying_key().to_bytes().to_vec(),
            capabilities: EdgeCapabilities::default(),
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected {
                since: chrono::Utc::now(),
            },
            last_heartbeat_at: None,
            enrolled_at: chrono::Utc::now(),
            display_name: String::new(),
        })
        .await
        .unwrap();
        let svc = RotateEdgeKeyService::new(
            repo.clone(),
            Arc::new(StubSecretStore),
            "transit/keys/test".to_string(),
            DEFAULT_TOKEN_TTL_SECONDS,
        );
        let exp = chrono::Utc::now().timestamp() + 600;
        let old_token = node_token(&node_id, "t-test", exp).await;
        let new_token = node_token(&node_id, "t-test", exp + 1).await;
        let presented = |signer: &SigningKey, token: &str| {
            let mut req = build_request(signer, &new_key, &node_id);
            if let Some(env) = req.current_envelope.as_mut() {
                env.node_security_token = token.to_string();
            }
            req
        };

        svc.rotate(presented(&old_key, &old_token))
            .await
            .expect("the rotation succeeds");
        assert!(repo
            .is_token_blacklisted(&node_id, &node_token_id(&old_token))
            .await
            .unwrap());
        assert_eq!(
            repo.get(&node_id).await.unwrap().unwrap().public_key,
            new_key.verifying_key().to_bytes().to_vec()
        );
        // The old token cannot rotate again, even signed by the new key.
        assert!(svc.rotate(presented(&new_key, &old_token)).await.is_err());
        // A revoked edge cannot rotate.
        repo.revoke(&node_id, chrono::Utc::now()).await.unwrap();
        assert!(svc.rotate(presented(&new_key, &new_token)).await.is_err());
    }

    /// A NodeSecurityToken for `node_id` in `tenant`, expiring at `exp`, as
    /// the stub Transit key signs one.
    async fn node_token(node_id: &NodeId, tenant: &str, exp: i64) -> String {
        crate::application::cluster::node_token::NodeTokenIssuer::new(
            Arc::new(StubSecretStore),
            "transit/keys/test".to_string(),
        )
        .issue(&serde_json::json!({
            "sub": node_id.0.to_string(),
            "role": "edge",
            "tid": tenant,
            "iat": chrono::Utc::now().timestamp(),
            "exp": exp,
        }))
        .await
        .unwrap()
    }

    /// ITEM-318 part 2 (DEC-117 clause 6, CLAUSE-935): the token a rotation
    /// presents is the one it replaces, signed for this edge in its tenant.
    /// Another edge's token, another tenant's, or no JWT at all is refused,
    /// and the key stays.
    #[tokio::test]
    async fn a_rotation_presenting_a_token_not_its_own_is_refused() {
        use ed25519_dalek::rand_core::UnwrapErr;
        use getrandom::SysRng;
        let mut rng = UnwrapErr(SysRng);
        let old_key = SigningKey::generate(&mut rng);
        let new_key = SigningKey::generate(&mut rng);
        let node_id = NodeId(uuid::Uuid::new_v4());
        let other = NodeId(uuid::Uuid::new_v4());
        let repo = Arc::new(StubRepo::default());
        repo.upsert(&EdgeDaemon {
            node_id,
            tenant_id: TenantId::new("t-test").unwrap(),
            public_key: old_key.verifying_key().to_bytes().to_vec(),
            capabilities: EdgeCapabilities::default(),
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected {
                since: chrono::Utc::now(),
            },
            last_heartbeat_at: None,
            enrolled_at: chrono::Utc::now(),
            display_name: String::new(),
        })
        .await
        .unwrap();
        let svc = RotateEdgeKeyService::new(
            repo.clone(),
            Arc::new(StubSecretStore),
            "transit/keys/test".to_string(),
            DEFAULT_TOKEN_TTL_SECONDS,
        );
        let exp = chrono::Utc::now().timestamp() + 600;
        for token in [
            node_token(&other, "t-test", exp).await,
            node_token(&node_id, "t-other", exp).await,
            "not-a-token".to_string(),
        ] {
            let mut req = build_request(&old_key, &new_key, &node_id);
            if let Some(env) = req.current_envelope.as_mut() {
                env.node_security_token = token;
            }
            assert!(svc.rotate(req).await.is_err());
        }
        assert_eq!(
            repo.get(&node_id).await.unwrap().unwrap().public_key,
            old_key.verifying_key().to_bytes().to_vec(),
            "a refused rotation keeps the key"
        );
    }

    /// `aegis edge token refresh` renews a token that may already have
    /// expired: the edge's own expired token is accepted and blacklisted.
    #[tokio::test]
    async fn a_rotation_presenting_its_own_expired_token_blacklists_it() {
        use ed25519_dalek::rand_core::UnwrapErr;
        use getrandom::SysRng;
        let mut rng = UnwrapErr(SysRng);
        let key = SigningKey::generate(&mut rng);
        let node_id = NodeId(uuid::Uuid::new_v4());
        let repo = Arc::new(StubRepo::default());
        repo.upsert(&EdgeDaemon {
            node_id,
            tenant_id: TenantId::new("t-test").unwrap(),
            public_key: key.verifying_key().to_bytes().to_vec(),
            capabilities: EdgeCapabilities::default(),
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected {
                since: chrono::Utc::now(),
            },
            last_heartbeat_at: None,
            enrolled_at: chrono::Utc::now(),
            display_name: String::new(),
        })
        .await
        .unwrap();
        let svc = RotateEdgeKeyService::new(
            repo.clone(),
            Arc::new(StubSecretStore),
            "transit/keys/test".to_string(),
            DEFAULT_TOKEN_TTL_SECONDS,
        );
        let past = chrono::Utc::now().timestamp() - 60;
        let expired = node_token(&node_id, "t-test", past).await;
        let mut req = build_request(&key, &key, &node_id);
        if let Some(env) = req.current_envelope.as_mut() {
            env.node_security_token = expired.clone();
        }
        svc.rotate(req)
            .await
            .expect("an edge may present its own expired token");
        assert!(repo
            .is_token_blacklisted(&node_id, &node_token_id(&expired))
            .await
            .unwrap());
    }

    /// ITEM-318: the daemon presents no token (`build_rotate_request` in
    /// `cli/src/commands/edge/grpc.rs` sends an empty `node_security_token`).
    /// A rotation that presents none blacklists nothing, so a later rotation
    /// of another edge, of another tenant, is not refused for a token nobody
    /// presented. The stub's blacklist is keyed by token id alone, as
    /// Postgres's `edge_token_blacklist` is.
    #[tokio::test]
    async fn a_rotation_presenting_no_token_refuses_no_other_edges_rotation() {
        use ed25519_dalek::rand_core::UnwrapErr;
        use getrandom::SysRng;
        let mut rng = UnwrapErr(SysRng);
        let repo = Arc::new(StubRepo::default());
        let mut edges = Vec::new();
        for tenant in ["t-one", "t-two"] {
            let key = SigningKey::generate(&mut rng);
            let node_id = NodeId(uuid::Uuid::new_v4());
            repo.upsert(&EdgeDaemon {
                node_id,
                tenant_id: TenantId::new(tenant).unwrap(),
                public_key: key.verifying_key().to_bytes().to_vec(),
                capabilities: EdgeCapabilities::default(),
                status: NodePeerStatus::Active,
                connection: EdgeConnectionState::Disconnected {
                    since: chrono::Utc::now(),
                },
                last_heartbeat_at: None,
                enrolled_at: chrono::Utc::now(),
                display_name: String::new(),
            })
            .await
            .unwrap();
            edges.push((key, node_id));
        }
        let svc = RotateEdgeKeyService::new(
            repo.clone(),
            Arc::new(StubSecretStore),
            "transit/keys/test".to_string(),
            DEFAULT_TOKEN_TTL_SECONDS,
        );
        let (one_key, one) = &edges[0];
        let (two_key, two) = &edges[1];

        svc.rotate(build_request(one_key, one_key, one))
            .await
            .expect("the first edge refreshes");
        assert!(
            !repo
                .is_token_blacklisted(two, &node_token_id(""))
                .await
                .unwrap(),
            "a rotation presenting no token must blacklist nothing"
        );
        svc.rotate(build_request(two_key, two_key, two))
            .await
            .expect("another tenant's edge refreshes after it");
    }

    #[tokio::test]
    async fn rotate_accepts_distinct_new_key() {
        use ed25519_dalek::rand_core::UnwrapErr;
        use getrandom::SysRng;
        let mut rng = UnwrapErr(SysRng);
        let signing_key = SigningKey::generate(&mut rng);
        let new_key = SigningKey::generate(&mut rng);
        let node_id = NodeId(uuid::Uuid::new_v4());
        let svc = make_service_and_seed(&signing_key, node_id).await;
        let req = build_request(&signing_key, &new_key, &node_id);
        let resp = svc
            .rotate(req)
            .await
            .expect("distinct-key rotate must succeed");
        assert!(!resp.node_security_token.is_empty());
    }
}
