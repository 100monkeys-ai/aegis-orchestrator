// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

use crate::domain::cluster::{
    ClusterEnrolmentTokenError, ClusterEnrolmentTokenRepository, NodeCapabilityAdvertisement,
    NodeChallenge, NodeChallengeRepository, NodeId, NodeRole,
};
use anyhow::{anyhow, Result};
use std::sync::Arc;

/// Prefix of the error `AttestNode` answers when the caps on unredeemed
/// challenges refuse a call (ITEM-23); the gRPC layer maps it to
/// `ResourceExhausted`.
pub const CHALLENGE_CAP_REFUSAL: &str = "Attestation refused: too many unredeemed challenges";

pub struct AttestNodeRequest {
    pub node_id: NodeId,
    pub role: NodeRole,
    pub public_key: Vec<u8>,
    pub capabilities: NodeCapabilityAdvertisement,
    pub grpc_address: String,
    /// Cluster enrolment token (security audit 002 §4.9). Single-use, opaque
    /// token bound to `node_id` at issue time. Required for non-edge roles.
    pub enrolment_token: String,
}

#[derive(Debug)]
pub struct AttestNodeResponse {
    pub challenge_nonce: Vec<u8>,
    pub challenge_id: uuid::Uuid,
}

pub struct AttestNodeUseCase {
    challenge_repo: Arc<dyn NodeChallengeRepository>,
    enrolment_token_repo: Arc<dyn ClusterEnrolmentTokenRepository>,
}

impl AttestNodeUseCase {
    pub fn new(
        challenge_repo: Arc<dyn NodeChallengeRepository>,
        enrolment_token_repo: Arc<dyn ClusterEnrolmentTokenRepository>,
    ) -> Self {
        Self {
            challenge_repo,
            enrolment_token_repo,
        }
    }

    pub async fn execute(&self, req: AttestNodeRequest) -> Result<AttestNodeResponse> {
        // Edge nodes use a different bootstrap surface — they present a
        // short-lived enrollment JWT on `ChallengeNode` (ADR-117 §C). Cluster
        // worker / controller / hybrid roles MUST present a single-use cluster
        // enrolment token on `AttestNode` (security audit 002 §4.9).
        if req.role != NodeRole::Edge {
            if req.enrolment_token.trim().is_empty() {
                return Err(anyhow!("Cluster admission denied: missing enrolment_token"));
            }
            match self
                .enrolment_token_repo
                .redeem(&req.enrolment_token, &req.node_id)
                .await
            {
                Ok(_bound_node_id) => {}
                Err(ClusterEnrolmentTokenError::NodeIdMismatch { .. }) => {
                    return Err(anyhow!(
                        "Cluster admission denied: enrolment token bound to a different node_id"
                    ));
                }
                Err(ClusterEnrolmentTokenError::NotFound) => {
                    return Err(anyhow!(
                        "Cluster admission denied: enrolment token unknown or already redeemed"
                    ));
                }
                Err(ClusterEnrolmentTokenError::Expired(_)) => {
                    return Err(anyhow!("Cluster admission denied: enrolment token expired"));
                }
                Err(ClusterEnrolmentTokenError::Malformed) => {
                    return Err(anyhow!(
                        "Cluster admission denied: enrolment token malformed"
                    ));
                }
                Err(ClusterEnrolmentTokenError::Other(e)) => {
                    return Err(anyhow!("Cluster admission token redemption failed: {e}"));
                }
            }
        }

        // ITEM-23 (ADR-059 §2.2): expired challenges were deleted only when
        // `ChallengeNode` read one, so a caller who never redeems left every
        // row behind. Sweep them, then bound what an unauthenticated Edge
        // caller can make the controller store.
        self.challenge_repo.delete_expired_challenges().await?;
        if req.role == NodeRole::Edge {
            use crate::domain::cluster::{
                MAX_PENDING_CHALLENGES_TOTAL, MAX_PENDING_EDGE_CHALLENGES_PER_NODE,
            };
            let pending = self
                .challenge_repo
                .count_pending_challenges(&req.node_id)
                .await?;
            if pending.for_node >= MAX_PENDING_EDGE_CHALLENGES_PER_NODE
                || pending.total >= MAX_PENDING_CHALLENGES_TOTAL
            {
                return Err(anyhow!(
                    "{CHALLENGE_CAP_REFUSAL}: {} for this node, {} in total",
                    pending.for_node,
                    pending.total
                ));
            }
        }

        let mut nonce = Vec::with_capacity(32);
        nonce.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        nonce.extend_from_slice(uuid::Uuid::new_v4().as_bytes());

        // 1. Create a new challenge
        let challenge = NodeChallenge {
            challenge_id: uuid::Uuid::new_v4(),
            node_id: req.node_id,
            nonce,
            public_key: req.public_key,
            role: req.role,
            capabilities: req.capabilities,
            grpc_address: req.grpc_address,
            created_at: chrono::Utc::now(),
        };

        // 2. Persist challenge (TTL handled by repo/domain)
        self.challenge_repo.save_challenge(&challenge).await?;

        Ok(AttestNodeResponse {
            challenge_nonce: challenge.nonce,
            challenge_id: challenge.challenge_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::cluster::{ClusterEnrolmentTokenError, ClusterEnrolmentTokenRepository};
    use async_trait::async_trait;
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use uuid::Uuid;

    struct InMemoryChallengeRepo {
        saved: Mutex<HashMap<Uuid, NodeChallenge>>,
    }

    #[async_trait]
    impl NodeChallengeRepository for InMemoryChallengeRepo {
        async fn save_challenge(&self, challenge: &NodeChallenge) -> anyhow::Result<()> {
            self.saved
                .lock()
                .insert(challenge.challenge_id, challenge.clone());
            Ok(())
        }
        async fn get_challenge(
            &self,
            challenge_id: &Uuid,
        ) -> anyhow::Result<Option<NodeChallenge>> {
            Ok(self.saved.lock().get(challenge_id).cloned())
        }
        async fn delete_challenge(&self, challenge_id: &Uuid) -> anyhow::Result<()> {
            self.saved.lock().remove(challenge_id);
            Ok(())
        }
        async fn delete_expired_challenges(&self) -> anyhow::Result<u64> {
            let mut saved = self.saved.lock();
            let before = saved.len();
            saved.retain(|_, c| !c.is_expired());
            Ok((before - saved.len()) as u64)
        }
        async fn count_pending_challenges(
            &self,
            node_id: &NodeId,
        ) -> anyhow::Result<crate::domain::cluster::PendingChallengeCounts> {
            let saved = self.saved.lock();
            let live = saved.values().filter(|c| !c.is_expired());
            Ok(crate::domain::cluster::PendingChallengeCounts {
                for_node: live.clone().filter(|c| &c.node_id == node_id).count() as u64,
                total: live.count() as u64,
            })
        }
    }

    /// In-memory enrolment-token repo: any non-empty token redeems exactly
    /// once and is bound to a configured `NodeId`. Mirrors the production
    /// guarantee provided by `INSERT ... ON CONFLICT DO NOTHING RETURNING`.
    struct InMemoryEnrolmentRepo {
        bound_node: NodeId,
        redeemed_tokens: Mutex<std::collections::HashSet<String>>,
    }

    #[async_trait]
    impl ClusterEnrolmentTokenRepository for InMemoryEnrolmentRepo {
        async fn redeem(
            &self,
            token: &str,
            presented_node_id: &NodeId,
        ) -> Result<NodeId, ClusterEnrolmentTokenError> {
            if token.trim().is_empty() {
                return Err(ClusterEnrolmentTokenError::Malformed);
            }
            // node_id binding is verified BEFORE redemption — a token presented
            // against the wrong node identity must NOT be consumed (so the
            // legitimate node can still redeem it).
            if presented_node_id != &self.bound_node {
                return Err(ClusterEnrolmentTokenError::NodeIdMismatch {
                    bound: self.bound_node,
                    presented: *presented_node_id,
                });
            }
            let mut set = self.redeemed_tokens.lock();
            if !set.insert(token.to_string()) {
                return Err(ClusterEnrolmentTokenError::NotFound);
            }
            Ok(self.bound_node)
        }
    }

    fn caps() -> NodeCapabilityAdvertisement {
        NodeCapabilityAdvertisement {
            gpu_count: 0,
            vram_gb: 0,
            cpu_cores: 1,
            available_memory_gb: 1,
            supported_runtimes: vec![],
            tags: vec![],
        }
    }

    /// Audit 002 §4.9 regression: an unauthenticated caller invoking
    /// `AttestNode` with a self-generated key and **no** enrolment token must
    /// be rejected. Prior to the fix this attempt silently produced a
    /// challenge and let the attacker proceed to ChallengeNode and join the
    /// cluster.
    #[tokio::test]
    async fn attest_node_rejects_self_generated_key_without_enrolment_token() {
        let challenge_repo = Arc::new(InMemoryChallengeRepo {
            saved: Mutex::new(HashMap::new()),
        });
        let bound = NodeId(Uuid::new_v4());
        let enrolment_repo = Arc::new(InMemoryEnrolmentRepo {
            bound_node: bound,
            redeemed_tokens: Mutex::new(Default::default()),
        });
        let uc = AttestNodeUseCase::new(challenge_repo.clone(), enrolment_repo);

        let attacker_node = NodeId(Uuid::new_v4());
        let attacker_pubkey = vec![0u8; 32];

        let err = uc
            .execute(AttestNodeRequest {
                node_id: attacker_node,
                role: NodeRole::Worker,
                public_key: attacker_pubkey,
                capabilities: caps(),
                grpc_address: "10.0.0.1:50056".to_string(),
                enrolment_token: String::new(),
            })
            .await
            .expect_err("attest must reject empty enrolment_token");
        let msg = format!("{err}");
        assert!(
            msg.contains("missing enrolment_token"),
            "unexpected error: {msg}"
        );

        // Confirm no challenge was persisted — the attacker never reached
        // step 1 of the handshake.
        assert!(
            challenge_repo.saved.lock().is_empty(),
            "no challenge should be persisted on rejection"
        );
    }

    /// Audit 002 §4.9 regression: a caller presenting a token bound to a
    /// different `node_id` must be rejected (cross-node token replay).
    #[tokio::test]
    async fn attest_node_rejects_token_bound_to_different_node() {
        let challenge_repo = Arc::new(InMemoryChallengeRepo {
            saved: Mutex::new(HashMap::new()),
        });
        let bound = NodeId(Uuid::new_v4());
        let attacker_node = NodeId(Uuid::new_v4());
        let enrolment_repo = Arc::new(InMemoryEnrolmentRepo {
            bound_node: bound,
            redeemed_tokens: Mutex::new(Default::default()),
        });
        let uc = AttestNodeUseCase::new(challenge_repo, enrolment_repo);

        let err = uc
            .execute(AttestNodeRequest {
                node_id: attacker_node,
                role: NodeRole::Worker,
                public_key: vec![0u8; 32],
                capabilities: caps(),
                grpc_address: "10.0.0.1:50056".to_string(),
                enrolment_token: "tid.secret".to_string(),
            })
            .await
            .expect_err("must reject token bound to different node");
        assert!(format!("{err}").contains("different node_id"));
    }

    /// Audit 002 §4.9 regression: enrolment tokens are single-use. A second
    /// redemption of the same token must be rejected even when the bound
    /// `node_id` matches.
    #[tokio::test]
    async fn attest_node_rejects_replayed_enrolment_token() {
        let challenge_repo = Arc::new(InMemoryChallengeRepo {
            saved: Mutex::new(HashMap::new()),
        });
        let bound = NodeId(Uuid::new_v4());
        let enrolment_repo = Arc::new(InMemoryEnrolmentRepo {
            bound_node: bound,
            redeemed_tokens: Mutex::new(Default::default()),
        });
        let uc = AttestNodeUseCase::new(challenge_repo, enrolment_repo);

        let make_req = |tok: &str| AttestNodeRequest {
            node_id: bound,
            role: NodeRole::Worker,
            public_key: vec![1u8; 32],
            capabilities: caps(),
            grpc_address: "10.0.0.1:50056".to_string(),
            enrolment_token: tok.to_string(),
        };

        uc.execute(make_req("token-A"))
            .await
            .expect("first attest should succeed");
        let err = uc
            .execute(make_req("token-A"))
            .await
            .expect_err("replay must be rejected");
        assert!(format!("{err}").contains("already redeemed"));
    }

    fn edge_req(node_id: NodeId) -> AttestNodeRequest {
        AttestNodeRequest {
            node_id,
            role: NodeRole::Edge,
            public_key: vec![2u8; 32],
            capabilities: caps(),
            grpc_address: String::new(),
            enrolment_token: String::new(),
        }
    }

    fn edge_use_case() -> (Arc<InMemoryChallengeRepo>, AttestNodeUseCase) {
        let challenge_repo = Arc::new(InMemoryChallengeRepo {
            saved: Mutex::new(HashMap::new()),
        });
        let enrolment_repo = Arc::new(InMemoryEnrolmentRepo {
            bound_node: NodeId(Uuid::new_v4()),
            redeemed_tokens: Mutex::new(Default::default()),
        });
        let uc = AttestNodeUseCase::new(challenge_repo.clone(), enrolment_repo);
        (challenge_repo, uc)
    }

    fn stored_edge_challenge(
        node_id: NodeId,
        created_at: chrono::DateTime<chrono::Utc>,
    ) -> NodeChallenge {
        NodeChallenge {
            challenge_id: Uuid::new_v4(),
            node_id,
            nonce: vec![0u8; 32],
            public_key: vec![2u8; 32],
            role: NodeRole::Edge,
            capabilities: caps(),
            grpc_address: String::new(),
            created_at,
        }
    }

    /// ITEM-23 (ADR-059 §2.2): `AttestNode` is unauthenticated for the Edge
    /// role and every call persisted a challenge row, so one caller could
    /// grow `node_challenges` without bound. Past the per-node cap of
    /// unredeemed challenges the call is refused and persists nothing.
    #[tokio::test]
    async fn attest_node_refuses_edge_challenge_past_per_node_cap() {
        let (repo, uc) = edge_use_case();
        let node = NodeId(Uuid::new_v4());
        for i in 0..5 {
            uc.execute(edge_req(node))
                .await
                .unwrap_or_else(|e| panic!("attest {} within the cap must succeed: {e}", i + 1));
        }
        let err = uc
            .execute(edge_req(node))
            .await
            .expect_err("a sixth unredeemed Edge challenge for one node must be refused");
        assert!(
            format!("{err}").contains("too many unredeemed challenges"),
            "unexpected error: {err}"
        );
        assert_eq!(
            repo.saved.lock().len(),
            5,
            "a refused attest must not persist a challenge"
        );
    }

    /// ITEM-23: a flood spread over fresh `node_id`s defeats a per-node cap
    /// alone, so the number of unredeemed challenges is also capped in total.
    #[tokio::test]
    async fn attest_node_refuses_edge_challenge_past_global_cap() {
        let (repo, uc) = edge_use_case();
        let now = chrono::Utc::now();
        {
            let mut saved = repo.saved.lock();
            for _ in 0..10_000 {
                let c = stored_edge_challenge(NodeId(Uuid::new_v4()), now);
                saved.insert(c.challenge_id, c);
            }
        }
        let err = uc
            .execute(edge_req(NodeId(Uuid::new_v4())))
            .await
            .expect_err("an Edge attest past the global cap must be refused");
        assert!(
            format!("{err}").contains("too many unredeemed challenges"),
            "unexpected error: {err}"
        );
        assert_eq!(
            repo.saved.lock().len(),
            10_000,
            "a refused attest must not persist a challenge"
        );
    }

    /// ITEM-23: expired challenges were deleted only when `ChallengeNode`
    /// ran, so a caller who never redeemed left every row behind. AttestNode
    /// now sweeps them, and an expired challenge does not count against the
    /// cap.
    #[tokio::test]
    async fn attest_node_sweeps_expired_challenges() {
        let (repo, uc) = edge_use_case();
        let node = NodeId(Uuid::new_v4());
        let stale = chrono::Utc::now() - chrono::Duration::minutes(10);
        {
            let mut saved = repo.saved.lock();
            for _ in 0..5 {
                let c = stored_edge_challenge(node, stale);
                saved.insert(c.challenge_id, c);
            }
        }
        uc.execute(edge_req(node))
            .await
            .expect("expired challenges must not count against the cap");
        let saved = repo.saved.lock();
        assert_eq!(saved.len(), 1, "expired challenges must be swept");
        assert!(saved.values().all(|c| !c.is_expired()));
    }
}
