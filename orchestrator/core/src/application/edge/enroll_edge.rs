// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §C — validate enrollment JWT, redeem `jti`, persist EdgeDaemon.
//!
//! Invoked from `ChallengeNode` when `bootstrap_proof::EnrollmentToken` is
//! present and the role is `Edge`. Returns the parsed claims so the caller
//! can mint a `NodeSecurityToken` carrying `tid`/`cep`.

use anyhow::{anyhow, Result};
use base64::Engine;
use chrono::{DateTime, Utc};
use std::sync::Arc;

use crate::domain::cluster::NodePeerStatus;
use crate::domain::edge::{
    EdgeCapabilities, EdgeConnectionState, EdgeDaemon, EdgeDaemonRepository, EdgeStatus,
    EnrollmentTokenClaims, EnrollmentTokenError, EnrollmentTokenRepository, KeyRevoked,
    NodeHeldByAnotherKey,
};
use crate::domain::secrets::SecretStore;
use crate::domain::shared_kernel::{NodeId, TenantId};

#[derive(thiserror::Error, Debug)]
pub enum EnrollEdgeError {
    #[error("invalid enrollment token format")]
    InvalidTokenFormat,
    #[error("token signature invalid")]
    InvalidSignature,
    #[error("token expired or not yet valid")]
    Expired,
    #[error("token audience mismatch (expected edge-enrollment)")]
    AudienceMismatch,
    #[error("token issued for another server")]
    WrongIssuer,
    #[error("token already redeemed")]
    AlreadyRedeemed,
    #[error("invalid tenant id: {0}")]
    InvalidTenant(String),
    /// ADR-117 clause 4 (ITEM-1474): the `node_id` is already enrolled under
    /// another tenant. A node never changes its tenant.
    #[error("node already enrolled under another tenant")]
    NodeEnrolledToAnotherTenant,
    #[error(transparent)]
    NodeHeld(#[from] NodeHeldByAnotherKey),
    #[error(transparent)]
    KeyRevoked(#[from] KeyRevoked),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub struct EnrollEdgeService {
    edge_repo: Arc<dyn EdgeDaemonRepository>,
    token_repo: Arc<dyn EnrollmentTokenRepository>,
    secret_store: Arc<dyn SecretStore>,
    signing_key_path: String,
    expected_issuer: String,
}

impl EnrollEdgeService {
    pub fn new(
        edge_repo: Arc<dyn EdgeDaemonRepository>,
        token_repo: Arc<dyn EnrollmentTokenRepository>,
        secret_store: Arc<dyn SecretStore>,
        signing_key_path: String,
        expected_issuer: String,
    ) -> Self {
        Self {
            edge_repo,
            token_repo,
            secret_store,
            signing_key_path,
            expected_issuer,
        }
    }

    /// Validate the JWT, atomically redeem its `jti`, persist a fresh
    /// EdgeDaemon row, and return the parsed claims.
    pub async fn enroll(
        &self,
        token: &str,
        node_id: NodeId,
        public_key: Vec<u8>,
        capabilities: EdgeCapabilities,
    ) -> Result<EnrollmentTokenClaims, EnrollEdgeError> {
        let claims = self.verify_and_parse(token).await?;

        // Audience check.
        if claims.aud != "edge-enrollment" {
            return Err(EnrollEdgeError::AudienceMismatch);
        }
        // Issuer check.
        if claims.iss != self.expected_issuer {
            return Err(EnrollEdgeError::WrongIssuer);
        }
        // Time window.
        let now = Utc::now().timestamp();
        if claims.exp <= now || claims.nbf > now {
            return Err(EnrollEdgeError::Expired);
        }

        let tenant_id = TenantId::new(claims.tid.clone())
            .map_err(|e| EnrollEdgeError::InvalidTenant(e.to_string()))?;

        // A node_id bound to one tenant is never rebound to another by a
        // fresh enrollment (ITEM-1474): the other tenant would receive the
        // edge's tool calls. Checked before the token is redeemed, so a
        // refused enrollment consumes nothing. Same-tenant re-enrollment stays
        // allowed, with another key only where neither machine runs builds. A
        // revoked node is enrolled by no key. The store checks both again as it
        // writes.
        let status = self.edge_repo.edge_status(&node_id).await?;
        if matches!(status, Some(EdgeStatus::Revoked { .. })) {
            return Err(KeyRevoked.into());
        }
        if let Some(existing) = self.edge_repo.get(&node_id).await? {
            if existing.tenant_id.as_str() != tenant_id.as_str() {
                return Err(EnrollEdgeError::NodeEnrolledToAnotherTenant);
            }
            if existing.public_key != public_key
                && (claims.machine.runs_builds || self.edge_repo.runs_builds(&node_id).await?)
            {
                return Err(NodeHeldByAnotherKey.into());
            }
        }

        // One-time use: atomic INSERT.
        let exp_at: DateTime<Utc> = DateTime::from_timestamp(claims.exp, 0)
            .ok_or_else(|| EnrollEdgeError::Other(anyhow!("invalid exp timestamp")))?;
        match self
            .token_repo
            .redeem(claims.jti, &tenant_id, &claims.sub, exp_at)
            .await
        {
            Ok(()) => {}
            Err(EnrollmentTokenError::AlreadyRedeemed) => {
                return Err(EnrollEdgeError::AlreadyRedeemed)
            }
            Err(EnrollmentTokenError::NotFound) => {
                return Err(EnrollEdgeError::Other(anyhow!("token not found")))
            }
            Err(EnrollmentTokenError::Other(e)) => return Err(EnrollEdgeError::Other(e)),
        }

        // The friendly name supplied at enrollment-token issuance is the
        // sole legitimate use of `claims.sub` here: Zaru's "Add Edge Host"
        // dialog feeds the operator-typed label through `issued_to` →
        // `Claims.sub`, where it survives a single decode and lands on the
        // EdgeDaemon row as the operator-facing display name. After this
        // point the JWT is consumed and the row owns the label.
        let display_name = claims.sub.clone();
        let edge = EdgeDaemon {
            node_id,
            tenant_id: tenant_id.clone(),
            public_key,
            capabilities: EdgeCapabilities {
                tags: claims.machine.labels.clone(),
                ..capabilities
            },
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected { since: Utc::now() },
            last_heartbeat_at: None,
            enrolled_at: Utc::now(),
            display_name,
        };
        self.edge_repo
            .enroll(&edge, claims.issued_by.as_ref(), claims.machine.runs_builds)
            .await?;
        Ok(claims)
    }

    async fn verify_and_parse(
        &self,
        token: &str,
    ) -> Result<EnrollmentTokenClaims, EnrollEdgeError> {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 {
            return Err(EnrollEdgeError::InvalidTokenFormat);
        }
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let sig_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(parts[2])
            .map_err(|_| EnrollEdgeError::InvalidTokenFormat)?;
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(&sig_bytes);
        let vault_sig = format!("vault:v1:{sig_b64}");

        let ok = self
            .secret_store
            .transit_verify(&self.signing_key_path, signing_input.as_bytes(), &vault_sig)
            .await
            .map_err(|e| EnrollEdgeError::Other(anyhow!("transit_verify: {e}")))?;
        if !ok {
            return Err(EnrollEdgeError::InvalidSignature);
        }

        let claims_json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(parts[1])
            .map_err(|_| EnrollEdgeError::InvalidTokenFormat)?;
        let claims: EnrollmentTokenClaims = serde_json::from_slice(&claims_json)
            .map_err(|_| EnrollEdgeError::InvalidTokenFormat)?;
        Ok(claims)
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::cluster::NodePeerStatus;
    use crate::domain::edge::EdgeCapabilities;
    use crate::domain::edge_enrollment::TokenIssuedBy;
    use crate::domain::secrets::{SecretStore, SecretsError, SensitiveString};
    use async_trait::async_trait;
    use base64::Engine;
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Mutex;

    /// Captures the last upserted EdgeDaemon so the test can assert
    /// `display_name` was populated from `claims.sub`.
    #[derive(Default)]
    struct CapturingEdgeRepo {
        last: Mutex<Option<crate::domain::edge::EdgeDaemon>>,
        /// Who the last enrollment was recorded for.
        by: Mutex<Option<TokenIssuedBy>>,
        /// Whether the last enrollment was for builds.
        runs_builds: Mutex<bool>,
        /// The row `get` answers: an edge already enrolled before this call.
        preexisting: Option<crate::domain::edge::EdgeDaemon>,
        /// Every node was revoked.
        revoked: bool,
    }

    #[async_trait]
    impl crate::domain::edge::EdgeDaemonRepository for CapturingEdgeRepo {
        async fn update_public_key(
            &self,
            _: &crate::domain::shared_kernel::NodeId,
            _: &[u8],
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn upsert(&self, edge: &crate::domain::edge::EdgeDaemon) -> anyhow::Result<()> {
            *self.last.lock().await = Some(edge.clone());
            Ok(())
        }
        async fn enroll(
            &self,
            edge: &crate::domain::edge::EdgeDaemon,
            by: Option<&TokenIssuedBy>,
            runs_builds: bool,
        ) -> anyhow::Result<()> {
            *self.by.lock().await = by.cloned();
            *self.runs_builds.lock().await = runs_builds;
            self.upsert(edge).await
        }
        async fn get(
            &self,
            _node_id: &NodeId,
        ) -> anyhow::Result<Option<crate::domain::edge::EdgeDaemon>> {
            Ok(self.preexisting.clone())
        }
        async fn edge_status(
            &self,
            _: &NodeId,
        ) -> anyhow::Result<Option<crate::domain::edge::EdgeStatus>> {
            use crate::domain::edge::EdgeStatus;
            let enrolled = self.preexisting.as_ref().map(|_| EdgeStatus::Enrolled);
            let at = chrono::Utc::now();
            Ok(if self.revoked {
                Some(EdgeStatus::Revoked { at })
            } else {
                enrolled
            })
        }
        async fn list_by_tenant(
            &self,
            _tenant_id: &TenantId,
        ) -> anyhow::Result<Vec<crate::domain::edge::EdgeDaemon>> {
            Ok(vec![])
        }
        async fn list_all(&self) -> anyhow::Result<Vec<crate::domain::edge::EdgeDaemon>> {
            Ok(self.last.lock().await.clone().into_iter().collect())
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
        async fn delete(&self, _: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct AcceptOnceTokenRepo {
        called: StdMutex<bool>,
    }

    #[async_trait]
    impl crate::domain::edge::EnrollmentTokenRepository for AcceptOnceTokenRepo {
        async fn redeem(
            &self,
            _jti: uuid::Uuid,
            _tenant: &TenantId,
            _issued_to: &str,
            _exp: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), crate::domain::edge::EnrollmentTokenError> {
            let mut c = self.called.lock().unwrap();
            if *c {
                return Err(crate::domain::edge::EnrollmentTokenError::AlreadyRedeemed);
            }
            *c = true;
            Ok(())
        }
    }

    /// Always-accept verifier: the unit test focuses on the post-verify
    /// assignment of `display_name`, not the JWS path covered elsewhere.
    struct AlwaysVerifyStore;
    #[async_trait]
    impl SecretStore for AlwaysVerifyStore {
        async fn read(
            &self,
            _: &str,
            _: &str,
        ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
            Ok(HashMap::new())
        }
        async fn write(
            &self,
            _: &str,
            _: &str,
            _: HashMap<String, SensitiveString>,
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
            Ok(String::new())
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

    fn make_jwt(claims: &serde_json::Value) -> String {
        let header_b = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{}");
        let claims_b = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(claims).unwrap());
        // Signature segment is opaque under the AlwaysVerifyStore; supply
        // a valid base64 byte to satisfy decode.
        let sig_b = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"sig");
        format!("{header_b}.{claims_b}.{sig_b}")
    }

    /// Regression: ADR-117 friendly name persistence. Zaru's "Add Edge
    /// Host" dialog feeds the operator-typed label through `issued_to` →
    /// JWT `sub`. Before this fix the orchestrator decoded `sub`,
    /// validated it once, then dropped it on the floor — so the hosts
    /// list had no label to display. This test enrolls a daemon and
    /// asserts the constructed `EdgeDaemon` carries the JWT `sub` as
    /// `display_name`.
    #[tokio::test]
    async fn enroll_populates_display_name_from_jwt_sub() {
        let edge_repo = std::sync::Arc::new(CapturingEdgeRepo::default());
        let token_repo = std::sync::Arc::new(AcceptOnceTokenRepo {
            called: StdMutex::new(false),
        });
        let svc = EnrollEdgeService::new(
            edge_repo.clone(),
            token_repo,
            std::sync::Arc::new(AlwaysVerifyStore),
            "transit/keys/test".into(),
            "issuer.test".into(),
        );

        let now = chrono::Utc::now();
        let claims = serde_json::json!({
            "tid": "t-test",
            "sub": "home-laptop",
            "jti": uuid::Uuid::new_v4(),
            "exp": (now + chrono::Duration::minutes(5)).timestamp(),
            "nbf": (now - chrono::Duration::minutes(1)).timestamp(),
            "aud": "edge-enrollment",
            "iss": "issuer.test",
            "cep": "controller.test:443",
        });
        let jwt = make_jwt(&claims);

        let result = svc
            .enroll(
                &jwt,
                NodeId::new(),
                vec![0u8; 32],
                EdgeCapabilities::default(),
            )
            .await
            .expect("enroll must succeed under always-verify stub");

        assert_eq!(
            result.sub, "home-laptop",
            "claims.sub must round-trip through verify_and_parse"
        );

        let stored = edge_repo
            .last
            .lock()
            .await
            .clone()
            .expect("EnrollEdgeService must upsert exactly one EdgeDaemon");
        assert_eq!(
            stored.display_name, "home-laptop",
            "display_name must be populated from claims.sub at enrollment \
             — Zaru's hosts list and rename UX depend on this field"
        );
    }

    fn enrolled_edge(raw: uuid::Uuid, tenant: &str) -> crate::domain::edge::EdgeDaemon {
        crate::domain::edge::EdgeDaemon {
            node_id: NodeId(raw),
            tenant_id: TenantId::new(tenant.to_string()).unwrap(),
            public_key: vec![1u8; 32],
            capabilities: EdgeCapabilities::default(),
            status: NodePeerStatus::Active,
            connection: EdgeConnectionState::Disconnected {
                since: chrono::Utc::now(),
            },
            last_heartbeat_at: None,
            enrolled_at: chrono::Utc::now(),
            display_name: "victim-host".into(),
        }
    }

    fn enrollment_jwt(tid: &str) -> String {
        let now = chrono::Utc::now();
        make_jwt(&serde_json::json!({
            "tid": tid,
            "sub": "attacker-host",
            "jti": uuid::Uuid::new_v4(),
            "exp": (now + chrono::Duration::minutes(5)).timestamp(),
            "nbf": (now - chrono::Duration::minutes(1)).timestamp(),
            "aud": "edge-enrollment",
            "iss": "issuer.test",
            "cep": "controller.test:443",
        }))
    }

    /// zaru ITEM-907: the machine's record names who had its token issued. The
    /// name typed for the machine is never taken for a person, and a token
    /// that names nobody records nobody.
    #[tokio::test]
    async fn the_enrolled_machine_is_recorded_for_who_had_its_token_issued() {
        let now = chrono::Utc::now();
        let mut claims = serde_json::json!({
            "tid": "t-owner",
            "sub": "person-2",
            "jti": uuid::Uuid::new_v4(),
            "exp": (now + chrono::Duration::minutes(5)).timestamp(),
            "nbf": (now - chrono::Duration::minutes(1)).timestamp(),
            "aud": "edge-enrollment",
            "iss": "issuer.test",
            "cep": "controller.test:443",
        });
        let person = TokenIssuedBy {
            caller: "person-1".into(),
            door: "seal_session".into(),
        };
        for by in [Some(person), None] {
            if let Some(by) = &by {
                claims["issued_by"] = serde_json::to_value(by).unwrap();
            } else {
                claims.as_object_mut().unwrap().remove("issued_by");
            }
            let edge_repo = std::sync::Arc::new(CapturingEdgeRepo::default());
            let svc = EnrollEdgeService::new(
                edge_repo.clone(),
                std::sync::Arc::new(AcceptOnceTokenRepo {
                    called: StdMutex::new(false),
                }),
                std::sync::Arc::new(AlwaysVerifyStore),
                "transit/keys/test".into(),
                "issuer.test".into(),
            );
            svc.enroll(
                &make_jwt(&claims),
                NodeId::new(),
                vec![0u8; 32],
                EdgeCapabilities::default(),
            )
            .await
            .map(|_| ())
            .expect("the enrollment");
            assert_eq!(*edge_repo.by.lock().await, by);
        }
    }

    /// DEC-117 clause 10: the machine is recorded for builds, with its labels
    /// as its tags, when its token says so, and not otherwise.
    #[tokio::test]
    async fn the_enrolled_machine_is_recorded_with_what_its_token_chose() {
        let now = chrono::Utc::now();
        let mut claims = serde_json::json!({
            "tid": "t-owner",
            "sub": "builder-1",
            "jti": uuid::Uuid::new_v4(),
            "exp": (now + chrono::Duration::minutes(5)).timestamp(),
            "nbf": (now - chrono::Duration::minutes(1)).timestamp(),
            "aud": "edge-enrollment",
            "iss": "issuer.test",
            "cep": "controller.test:443",
        });
        for chosen in [false, true] {
            if chosen {
                claims["runs_builds"] = true.into();
                claims["labels"] = serde_json::json!(["linux", "gpu"]);
            }
            let edge_repo = std::sync::Arc::new(CapturingEdgeRepo::default());
            let svc = EnrollEdgeService::new(
                edge_repo.clone(),
                std::sync::Arc::new(AcceptOnceTokenRepo {
                    called: StdMutex::new(false),
                }),
                std::sync::Arc::new(AlwaysVerifyStore),
                "transit/keys/test".into(),
                "issuer.test".into(),
            );
            svc.enroll(
                &make_jwt(&claims),
                NodeId::new(),
                vec![0u8; 32],
                EdgeCapabilities::default(),
            )
            .await
            .map(|_| ())
            .expect("the enrollment");
            assert_eq!(*edge_repo.runs_builds.lock().await, chosen);
            let stored = edge_repo.last.lock().await.clone().expect("a row");
            let labels: &[&str] = if chosen { &["linux", "gpu"] } else { &[] };
            assert_eq!(stored.capabilities.tags, labels);
        }
    }

    /// Regression (ITEM-1474, ADR-117 clause 4): tenant B, holding its own
    /// enrollment token and tenant A's edge `node_id`, must not rebind A's
    /// edge. Before the fix `enroll` never read the existing row and the
    /// upsert overwrote `tenant_id`, so B's tool calls ran on A's host.
    #[tokio::test]
    async fn enroll_refuses_node_id_enrolled_under_another_tenant() {
        let raw = uuid::Uuid::new_v4();
        let edge_repo = std::sync::Arc::new(CapturingEdgeRepo {
            preexisting: Some(enrolled_edge(raw, "t-victim")),
            ..Default::default()
        });
        let token_repo = std::sync::Arc::new(AcceptOnceTokenRepo {
            called: StdMutex::new(false),
        });
        let svc = EnrollEdgeService::new(
            edge_repo.clone(),
            token_repo.clone(),
            std::sync::Arc::new(AlwaysVerifyStore),
            "transit/keys/test".into(),
            "issuer.test".into(),
        );

        let result = svc
            .enroll(
                &enrollment_jwt("t-attacker"),
                NodeId(raw),
                vec![2u8; 32],
                EdgeCapabilities::default(),
            )
            .await;

        assert!(
            result.is_err(),
            "enrolling a node_id already bound to another tenant must be refused"
        );
        assert!(
            edge_repo.last.lock().await.is_none(),
            "a refused enrollment must not write the edge row (tenant and key unchanged)"
        );
        assert!(
            !*token_repo.called.lock().unwrap(),
            "the refusal comes before the enrollment token is redeemed"
        );
    }

    /// A machine that is enrolled for builds under a node id of another key is
    /// told to have that one revoked first, and its token is not used up. The
    /// machine that holds the key enrolls again.
    #[tokio::test]
    async fn a_node_is_enrolled_for_builds_by_the_key_that_holds_it() {
        let raw = uuid::Uuid::new_v4();
        let now = chrono::Utc::now();
        let jwt = make_jwt(&serde_json::json!({
            "tid": "t-owner",
            "sub": "builder-1",
            "jti": uuid::Uuid::new_v4(),
            "exp": (now + chrono::Duration::minutes(5)).timestamp(),
            "nbf": (now - chrono::Duration::minutes(1)).timestamp(),
            "aud": "edge-enrollment",
            "iss": "issuer.test",
            "cep": "controller.test:443",
            "runs_builds": true,
            "labels": ["linux"],
        }));
        for (key, same) in [(vec![2u8; 32], false), (vec![1u8; 32], true)] {
            let edge_repo = std::sync::Arc::new(CapturingEdgeRepo {
                preexisting: Some(enrolled_edge(raw, "t-owner")),
                ..Default::default()
            });
            let token_repo = std::sync::Arc::new(AcceptOnceTokenRepo {
                called: StdMutex::new(false),
            });
            let svc = EnrollEdgeService::new(
                edge_repo.clone(),
                token_repo.clone(),
                std::sync::Arc::new(AlwaysVerifyStore),
                "transit/keys/test".into(),
                "issuer.test".into(),
            );
            let enrolled = svc
                .enroll(&jwt, NodeId(raw), key, EdgeCapabilities::default())
                .await;
            assert_eq!(edge_repo.last.lock().await.is_some(), same);
            assert_eq!(*token_repo.called.lock().unwrap(), same);
            match enrolled {
                Ok(_) => assert!(same),
                Err(refused) => {
                    let refused = refused.to_string();
                    for part in ["another key", "Revoke it", "aegis edge logout", "group"] {
                        assert!(refused.contains(part), "{refused}");
                    }
                }
            }
        }
    }

    /// A host that was revoked is told how to come back, and its token is not
    /// used up.
    #[tokio::test]
    async fn a_revoked_node_is_enrolled_by_no_key() {
        let edge_repo = std::sync::Arc::new(CapturingEdgeRepo {
            revoked: true,
            ..Default::default()
        });
        let token_repo = std::sync::Arc::new(AcceptOnceTokenRepo {
            called: StdMutex::new(false),
        });
        let svc = EnrollEdgeService::new(
            edge_repo.clone(),
            token_repo.clone(),
            std::sync::Arc::new(AlwaysVerifyStore),
            "transit/keys/test".into(),
            "issuer.test".into(),
        );
        let refused = svc
            .enroll(
                &enrollment_jwt("t-owner"),
                NodeId::new(),
                vec![2u8; 32],
                EdgeCapabilities::default(),
            )
            .await
            .map(|_| ())
            .expect_err("a revoked node")
            .to_string();
        assert!(refused.contains("aegis edge logout"), "{refused}");
        assert!(edge_repo.last.lock().await.is_none());
        assert!(!*token_repo.called.lock().unwrap());
    }

    #[tokio::test]
    async fn a_token_of_another_server_is_refused_as_that() {
        let svc = EnrollEdgeService::new(
            std::sync::Arc::new(CapturingEdgeRepo::default()),
            std::sync::Arc::new(AcceptOnceTokenRepo {
                called: StdMutex::new(false),
            }),
            std::sync::Arc::new(AlwaysVerifyStore),
            "transit/keys/test".into(),
            "issuer.other".into(),
        );
        let answer = svc
            .enroll(
                &enrollment_jwt("t-owner"),
                NodeId::new(),
                vec![2u8; 32],
                EdgeCapabilities::default(),
            )
            .await;
        assert!(matches!(answer, Err(EnrollEdgeError::WrongIssuer)));
    }

    /// Re-enrolling an edge under the tenant that already owns it stays allowed.
    #[tokio::test]
    async fn enroll_allows_reenrollment_under_same_tenant() {
        let raw = uuid::Uuid::new_v4();
        let edge_repo = std::sync::Arc::new(CapturingEdgeRepo {
            preexisting: Some(enrolled_edge(raw, "t-owner")),
            ..Default::default()
        });
        let svc = EnrollEdgeService::new(
            edge_repo.clone(),
            std::sync::Arc::new(AcceptOnceTokenRepo {
                called: StdMutex::new(false),
            }),
            std::sync::Arc::new(AlwaysVerifyStore),
            "transit/keys/test".into(),
            "issuer.test".into(),
        );
        svc.enroll(
            &enrollment_jwt("t-owner"),
            NodeId(raw),
            vec![2u8; 32],
            EdgeCapabilities::default(),
        )
        .await
        .map(|_| ())
        .expect("same-tenant re-enrollment must succeed");
        let stored = edge_repo.last.lock().await.clone().expect("row upserted");
        assert_eq!(stored.tenant_id.as_str(), "t-owner");
    }
}
