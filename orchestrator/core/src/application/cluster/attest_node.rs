// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

use crate::application::cluster::decommission::refuse_decommissioned;
use crate::domain::cluster::{
    ClusterEnrolmentTokenError, ClusterEnrolmentTokenRepository, NodeCapabilityAdvertisement,
    NodeChallenge, NodeChallengeRepository, NodeClusterRepository, NodeId, NodeRegistryRepository,
    NodeRole, MAX_ATTESTED_ADDRESS_BYTES, MAX_ATTESTED_LABELS, MAX_ATTESTED_LABEL_BYTES,
    NODE_PUBLIC_KEY_BYTES,
};
use anyhow::{anyhow, Result};
use std::sync::Arc;

/// Prefix of the error `AttestNode` answers when the caps on unredeemed
/// challenges refuse a call (ITEM-23); the gRPC layer maps it to
/// `ResourceExhausted`.
pub const CHALLENGE_CAP_REFUSAL: &str = "Attestation refused: too many unredeemed challenges";

/// Prefix of the error `AttestNode` answers when a field is outside its
/// limits; the gRPC layer maps it to `InvalidArgument`.
pub const ATTESTED_FIELD_REFUSAL: &str = "Attestation refused: field outside its limits";

/// Refuse a request with a field the challenge row has no room for. The
/// refusal names the field and its size, never its content.
fn check_field_limits(req: &AttestNodeRequest) -> Result<()> {
    if req.public_key.len() != NODE_PUBLIC_KEY_BYTES {
        return Err(anyhow!(
            "{ATTESTED_FIELD_REFUSAL}: public_key has {} bytes, not {NODE_PUBLIC_KEY_BYTES}",
            req.public_key.len()
        ));
    }
    if req.grpc_address.len() > MAX_ATTESTED_ADDRESS_BYTES {
        return Err(anyhow!(
            "{ATTESTED_FIELD_REFUSAL}: grpc_address has {} bytes, at most \
             {MAX_ATTESTED_ADDRESS_BYTES} are taken",
            req.grpc_address.len()
        ));
    }
    for (field, labels) in [
        ("supported_runtimes", &req.capabilities.supported_runtimes),
        ("tags", &req.capabilities.tags),
    ] {
        if labels.len() > MAX_ATTESTED_LABELS {
            return Err(anyhow!(
                "{ATTESTED_FIELD_REFUSAL}: {field} has {} entries, at most \
                 {MAX_ATTESTED_LABELS} are taken",
                labels.len()
            ));
        }
        if let Some(long) = labels.iter().find(|l| l.len() > MAX_ATTESTED_LABEL_BYTES) {
            return Err(anyhow!(
                "{ATTESTED_FIELD_REFUSAL}: {field} has an entry of {} bytes, at most \
                 {MAX_ATTESTED_LABEL_BYTES} are taken",
                long.len()
            ));
        }
    }
    Ok(())
}

pub struct AttestNodeRequest {
    pub node_id: NodeId,
    pub role: NodeRole,
    pub public_key: Vec<u8>,
    pub capabilities: NodeCapabilityAdvertisement,
    pub grpc_address: String,
    /// Cluster enrolment token (security audit 002 §4.9). Single-use, opaque
    /// token bound to `node_id` and `role` at issue time. Required for
    /// non-edge roles.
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
    /// The peers `ChallengeNode` admitted, each with the Ed25519 key pinned
    /// at its admission (ITEM-76).
    cluster_repo: Arc<dyn NodeClusterRepository>,
    /// Says which nodes an operator decommissioned (ADR-061).
    registry_repo: Arc<dyn NodeRegistryRepository>,
}

impl AttestNodeUseCase {
    pub fn new(
        challenge_repo: Arc<dyn NodeChallengeRepository>,
        enrolment_token_repo: Arc<dyn ClusterEnrolmentTokenRepository>,
        cluster_repo: Arc<dyn NodeClusterRepository>,
        registry_repo: Arc<dyn NodeRegistryRepository>,
    ) -> Self {
        Self {
            challenge_repo,
            enrolment_token_repo,
            cluster_repo,
            registry_repo,
        }
    }

    pub async fn execute(&self, req: AttestNodeRequest) -> Result<AttestNodeResponse> {
        // Before anything is read, redeemed or stored.
        check_field_limits(&req)?;

        // Before the enrolment token is redeemed, so it is not used up.
        refuse_decommissioned(self.registry_repo.as_ref(), &req.node_id).await?;

        // ITEM-76 (ADR-059 §2.2, §8): a node `ChallengeNode` already admitted
        // re-attests to refresh its `NodeSecurityToken`. The enrolment token
        // is single-use and was redeemed at admission, so the re-attestation
        // is proven instead by the key pinned on the node's peer row: the
        // challenge below carries that key, and `ChallengeNode` issues a
        // token only for a signature it verifies. Another key or another
        // role is a new admission and redeems an unredeemed token. A
        // deregistered node has no peer row and is admitted anew.
        let pinned_reattestation = req.role != NodeRole::Edge
            && self
                .cluster_repo
                .find_peer(&req.node_id)
                .await?
                .is_some_and(|peer| peer.role == req.role && peer.public_key == req.public_key);

        // Edge nodes use a different bootstrap surface — they present a
        // short-lived enrollment JWT on `ChallengeNode` (ADR-117 §C). Cluster
        // worker / controller / hybrid roles MUST present a single-use cluster
        // enrolment token on `AttestNode` to be admitted (security audit 002
        // §4.9).
        if req.role != NodeRole::Edge && !pinned_reattestation {
            if req.enrolment_token.trim().is_empty() {
                return Err(anyhow!("Cluster admission denied: missing enrolment_token"));
            }
            match self
                .enrolment_token_repo
                .redeem(&req.enrolment_token, &req.node_id, req.role)
                .await
            {
                Ok(_bound_node_id) => {}
                Err(ClusterEnrolmentTokenError::NodeIdMismatch { .. }) => {
                    return Err(anyhow!(
                        "Cluster admission denied: enrolment token bound to a different node_id"
                    ));
                }
                Err(ClusterEnrolmentTokenError::RoleMismatch { bound, presented }) => {
                    return Err(anyhow!(
                        "Cluster admission denied: enrolment token issued for role {bound:?}, presented for {presented:?}"
                    ));
                }
                Err(ClusterEnrolmentTokenError::NoRole) => {
                    return Err(anyhow!(
                        "Cluster admission denied: enrolment token names no role; issue a new one for the node's spec.cluster.role with `aegis node enrol-token --node-id <uuid> --role <role>`"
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
        // caller can make the controller store. A pinned-key re-attestation
        // is unauthenticated until `ChallengeNode` too (anyone may present a
        // peer's public key), so it is held to the same caps (ITEM-76).
        self.challenge_repo.delete_expired_challenges().await?;
        if req.role == NodeRole::Edge || pinned_reattestation {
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
    use crate::application::cluster::decommission::test_support::RegistryHolding;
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
    /// once, is bound to a configured `NodeId` and was issued for a worker.
    /// Mirrors the production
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
            presented_role: NodeRole,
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
            if presented_role != NodeRole::Worker {
                return Err(ClusterEnrolmentTokenError::RoleMismatch {
                    bound: NodeRole::Worker,
                    presented: presented_role,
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
        let uc = AttestNodeUseCase::new(
            challenge_repo.clone(),
            enrolment_repo,
            Arc::new(AdmittedPeers::default()),
            Arc::new(RegistryHolding(None)),
        );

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
        let uc = AttestNodeUseCase::new(
            challenge_repo,
            enrolment_repo,
            Arc::new(AdmittedPeers::default()),
            Arc::new(RegistryHolding(None)),
        );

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
        let uc = AttestNodeUseCase::new(
            challenge_repo,
            enrolment_repo,
            Arc::new(AdmittedPeers::default()),
            Arc::new(RegistryHolding(None)),
        );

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
        let uc = AttestNodeUseCase::new(
            challenge_repo.clone(),
            enrolment_repo,
            Arc::new(AdmittedPeers::default()),
            Arc::new(RegistryHolding(None)),
        );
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

    /// Every field an attestation stores has a limit of its own: at the limit
    /// the call is answered and stores its challenge, one past it the call is
    /// refused and stores nothing.
    #[tokio::test]
    async fn attest_node_stores_each_field_up_to_its_limit() {
        type Set = fn(&mut AttestNodeRequest, usize);
        fn address_of(req: &mut AttestNodeRequest, bytes: usize) {
            req.grpc_address = "a".repeat(bytes);
        }
        fn runtimes(req: &mut AttestNodeRequest, count: usize) {
            req.capabilities.supported_runtimes = vec!["docker".to_string(); count];
        }
        fn runtime_of(req: &mut AttestNodeRequest, bytes: usize) {
            req.capabilities.supported_runtimes = vec!["r".repeat(bytes)];
        }
        fn tags(req: &mut AttestNodeRequest, count: usize) {
            req.capabilities.tags = vec!["gpu".to_string(); count];
        }
        fn tag_of(req: &mut AttestNodeRequest, bytes: usize) {
            req.capabilities.tags = vec!["t".repeat(bytes)];
        }
        let fields: [(&str, usize, Set); 5] = [
            ("grpc_address", 300, address_of),
            ("supported_runtimes", 32, runtimes),
            ("supported_runtimes", 128, runtime_of),
            ("tags", 32, tags),
            ("tags", 128, tag_of),
        ];
        for (field, limit, set) in fields {
            let (repo, uc) = edge_use_case();
            let mut at_limit = edge_req(NodeId(Uuid::new_v4()));
            set(&mut at_limit, limit);
            uc.execute(at_limit)
                .await
                .unwrap_or_else(|e| panic!("{field} at {limit} must be answered: {e}"));
            assert_eq!(repo.saved.lock().len(), 1);

            let mut past = edge_req(NodeId(Uuid::new_v4()));
            set(&mut past, limit + 1);
            let err = uc
                .execute(past)
                .await
                .expect_err("one past the limit must be refused");
            assert!(format!("{err}").contains(field), "unexpected error: {err}");
            assert_eq!(repo.saved.lock().len(), 1, "a refusal stores nothing");
        }
    }

    /// An Ed25519 public key is 32 bytes; no other length is stored.
    #[tokio::test]
    async fn attest_node_takes_a_public_key_of_32_bytes_only() {
        let (repo, uc) = edge_use_case();
        for len in [0, 31, 33] {
            let mut req = edge_req(NodeId(Uuid::new_v4()));
            req.public_key = vec![2u8; len];
            let err = uc
                .execute(req)
                .await
                .expect_err("a key of another length must be refused");
            assert!(
                format!("{err}").contains("public_key"),
                "unexpected error: {err}"
            );
        }
        assert!(repo.saved.lock().is_empty());
        uc.execute(edge_req(NodeId(Uuid::new_v4())))
            .await
            .expect("a key of 32 bytes is answered");
    }

    /// The fields are checked before the single-use enrolment token is
    /// redeemed, so a worker that corrects its settings can still use it.
    #[tokio::test]
    async fn attest_node_checks_the_fields_before_it_redeems_a_token() {
        let node = NodeId(Uuid::new_v4());
        let enrolment_repo = Arc::new(InMemoryEnrolmentRepo {
            bound_node: node,
            redeemed_tokens: Mutex::new(Default::default()),
        });
        let uc = AttestNodeUseCase::new(
            Arc::new(InMemoryChallengeRepo {
                saved: Mutex::new(HashMap::new()),
            }),
            enrolment_repo.clone(),
            Arc::new(AdmittedPeers::default()),
            Arc::new(RegistryHolding(None)),
        );
        let worker = |tags: usize| {
            let mut req = edge_req(node);
            req.role = NodeRole::Worker;
            req.enrolment_token = "tid.secret".to_string();
            req.capabilities.tags = vec!["gpu".to_string(); tags];
            req
        };
        uc.execute(worker(33))
            .await
            .expect_err("33 tags are one too many");
        assert!(enrolment_repo.redeemed_tokens.lock().is_empty());
        uc.execute(worker(32))
            .await
            .expect("the same token admits the corrected call");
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

    // ─── aegis-architecture ITEM-76 (ADR-059 §2.2, §8): token refresh ──────
    //
    // A worker refreshes its `NodeSecurityToken` by attesting again before
    // it expires. It re-presented its single-use enrolment token, already
    // redeemed at admission, so the refresh was refused and the worker
    // dropped out of the cluster an hour after it joined. A node that
    // `ChallengeNode` admitted is proven by the Ed25519 key pinned on its
    // peer row: its re-attestation is challenged against that key and
    // redeems no enrolment token. A different key or a different role is a
    // new admission and still needs an unredeemed token.

    use crate::domain::cluster::{
        NodeClusterRepository, NodePeer, NodePeerStatus, RegistryStatus,
    };

    /// The peers `ChallengeNode` admitted; `AttestNode` reads `find_peer`.
    #[derive(Default)]
    struct AdmittedPeers {
        peers: Mutex<Vec<NodePeer>>,
    }

    #[async_trait]
    impl NodeClusterRepository for AdmittedPeers {
        async fn upsert_peer(&self, peer: &NodePeer) -> anyhow::Result<()> {
            let mut peers = self.peers.lock();
            peers.retain(|p| p.node_id != peer.node_id);
            peers.push(peer.clone());
            Ok(())
        }
        async fn find_peer(&self, node_id: &NodeId) -> anyhow::Result<Option<NodePeer>> {
            Ok(self
                .peers
                .lock()
                .iter()
                .find(|p| &p.node_id == node_id)
                .cloned())
        }
        async fn list_peers_by_status(&self, _: NodePeerStatus) -> anyhow::Result<Vec<NodePeer>> {
            Ok(vec![])
        }
        async fn record_heartbeat(
            &self,
            _: &NodeId,
            _: crate::domain::cluster::ResourceSnapshot,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn mark_unhealthy(
            &self,
            _: &NodeId,
            _: crate::domain::cluster_membership::DutyFence,
        ) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn start_drain(&self, _: &NodeId) -> anyhow::Result<()> {
            Ok(())
        }
        async fn deregister(&self, node_id: &NodeId, _: &str) -> anyhow::Result<()> {
            self.peers.lock().retain(|p| &p.node_id != node_id);
            Ok(())
        }
        async fn get_config_version(&self, _: &NodeId) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        async fn record_config_version(&self, _: &NodeId, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn list_all_peers(&self) -> anyhow::Result<Vec<NodePeer>> {
            Ok(self.peers.lock().clone())
        }
        async fn count_by_status(&self) -> anyhow::Result<HashMap<NodePeerStatus, usize>> {
            Ok(HashMap::new())
        }
    }

    const PINNED_KEY: [u8; 32] = [1u8; 32];

    fn worker_req(node_id: NodeId, role: NodeRole, key: [u8; 32], tok: &str) -> AttestNodeRequest {
        AttestNodeRequest {
            node_id,
            role,
            public_key: key.to_vec(),
            capabilities: caps(),
            grpc_address: "10.0.0.1:50056".to_string(),
            enrolment_token: tok.to_string(),
        }
    }

    /// Admits `node` the way production does: `AttestNode` redeems the
    /// token, then `ChallengeNode` pins the key on the node's peer row.
    async fn admitted_worker() -> (
        NodeId,
        Arc<InMemoryChallengeRepo>,
        Arc<AdmittedPeers>,
        AttestNodeUseCase,
    ) {
        let node = NodeId(Uuid::new_v4());
        let challenge_repo = Arc::new(InMemoryChallengeRepo {
            saved: Mutex::new(HashMap::new()),
        });
        let enrolment_repo = Arc::new(InMemoryEnrolmentRepo {
            bound_node: node,
            redeemed_tokens: Mutex::new(Default::default()),
        });
        let peers = Arc::new(AdmittedPeers::default());
        let uc = AttestNodeUseCase::new(
            challenge_repo.clone(),
            enrolment_repo,
            peers.clone(),
            Arc::new(RegistryHolding(None)),
        );
        uc.execute(worker_req(node, NodeRole::Worker, PINNED_KEY, "token-A"))
            .await
            .expect("admission with an unredeemed token must succeed");
        let now = chrono::Utc::now();
        peers
            .upsert_peer(&NodePeer {
                node_id: node,
                role: NodeRole::Worker,
                public_key: PINNED_KEY.to_vec(),
                capabilities: caps(),
                grpc_address: "10.0.0.1:50056".to_string(),
                status: NodePeerStatus::Active,
                last_heartbeat_at: now,
                registered_at: now,
            })
            .await
            .unwrap();
        challenge_repo.saved.lock().clear();
        (node, challenge_repo, peers, uc)
    }

    /// ITEM-76: the refresh of an admitted worker, which re-presents its
    /// redeemed token or presents none, is challenged against its pinned key
    /// instead of being refused.
    #[tokio::test]
    async fn admitted_worker_reattests_with_its_pinned_key_after_its_token_was_redeemed() {
        let (node, challenge_repo, _peers, uc) = admitted_worker().await;

        uc.execute(worker_req(node, NodeRole::Worker, PINNED_KEY, "token-A"))
            .await
            .expect("a refresh re-presenting the redeemed token must be challenged");
        uc.execute(worker_req(node, NodeRole::Worker, PINNED_KEY, ""))
            .await
            .expect("a refresh presenting no token must be challenged");

        let saved = challenge_repo.saved.lock();
        assert_eq!(saved.len(), 2, "each refresh must persist one challenge");
        assert!(
            saved
                .values()
                .all(|c| c.node_id == node && c.public_key == PINNED_KEY),
            "a refresh must be challenged against the pinned key"
        );
    }

    /// ITEM-76: a caller presenting an admitted node's id with another key is
    /// a new admission; with the redeemed token or none it is refused and
    /// stores no challenge.
    #[tokio::test]
    async fn reattestation_with_another_key_still_needs_an_unredeemed_token() {
        let (node, challenge_repo, _peers, uc) = admitted_worker().await;
        let other_key = [9u8; 32];

        let err = uc
            .execute(worker_req(node, NodeRole::Worker, other_key, "token-A"))
            .await
            .expect_err("another key with the redeemed token must be refused");
        assert!(format!("{err}").contains("already redeemed"), "{err}");
        let err = uc
            .execute(worker_req(node, NodeRole::Worker, other_key, ""))
            .await
            .expect_err("another key with no token must be refused");
        assert!(
            format!("{err}").contains("missing enrolment_token"),
            "{err}"
        );
        assert!(challenge_repo.saved.lock().is_empty());
    }

    /// ITEM-76: the pinned key re-attests only the role it was admitted
    /// with; claiming another role is a new admission.
    #[tokio::test]
    async fn reattestation_under_another_role_still_needs_an_unredeemed_token() {
        let (node, challenge_repo, _peers, uc) = admitted_worker().await;

        let err = uc
            .execute(worker_req(node, NodeRole::Controller, PINNED_KEY, ""))
            .await
            .expect_err("the pinned key under another role must be refused");
        assert!(
            format!("{err}").contains("missing enrolment_token"),
            "{err}"
        );
        assert!(challenge_repo.saved.lock().is_empty());
    }

    /// A token admits the role it was issued for. Presented under another role
    /// it stores no challenge and still admits its own role.
    #[tokio::test]
    async fn an_enrolment_token_admits_the_role_it_was_issued_for() {
        let node = NodeId(Uuid::new_v4());
        let challenge_repo = Arc::new(InMemoryChallengeRepo {
            saved: Mutex::new(HashMap::new()),
        });
        let enrolment_repo = Arc::new(InMemoryEnrolmentRepo {
            bound_node: node,
            redeemed_tokens: Mutex::new(Default::default()),
        });
        let uc = AttestNodeUseCase::new(
            challenge_repo.clone(),
            enrolment_repo,
            Arc::new(AdmittedPeers::default()),
            Arc::new(RegistryHolding(None)),
        );

        for role in [NodeRole::Controller, NodeRole::Hybrid] {
            let err = uc
                .execute(worker_req(node, role, PINNED_KEY, "token-A"))
                .await
                .expect_err("a worker's token must admit no other role");
            assert!(
                format!("{err}").contains("issued for role Worker"),
                "{role:?}: {err}"
            );
        }
        assert!(challenge_repo.saved.lock().is_empty());

        uc.execute(worker_req(node, NodeRole::Worker, PINNED_KEY, "token-A"))
            .await
            .expect("the token still admits the role it was issued for");
        let saved = challenge_repo.saved.lock();
        assert_eq!(saved.len(), 1);
        assert!(saved.values().all(|c| c.role == NodeRole::Worker));
    }

    /// Holds tokens issued before tokens named a role.
    struct TokensWithoutARole;

    #[async_trait]
    impl ClusterEnrolmentTokenRepository for TokensWithoutARole {
        async fn redeem(
            &self,
            _: &str,
            _: &NodeId,
            _: NodeRole,
        ) -> Result<NodeId, ClusterEnrolmentTokenError> {
            Err(ClusterEnrolmentTokenError::NoRole)
        }
    }

    /// The refusal of a token without a role names the command that issues the
    /// next one, with its role, and does not repeat the token.
    #[tokio::test]
    async fn a_token_without_a_role_is_refused_with_the_command_for_a_new_one() {
        let uc = AttestNodeUseCase::new(
            Arc::new(InMemoryChallengeRepo {
                saved: Mutex::new(HashMap::new()),
            }),
            Arc::new(TokensWithoutARole),
            Arc::new(AdmittedPeers::default()),
            Arc::new(RegistryHolding(None)),
        );
        let node = NodeId(Uuid::new_v4());

        let said = uc
            .execute(worker_req(node, NodeRole::Hybrid, PINNED_KEY, "token-A"))
            .await
            .expect_err("a token without a role admits no node")
            .to_string();

        assert!(
            said.contains("aegis node enrol-token --node-id <uuid> --role <role>"),
            "{said}"
        );
        assert!(said.contains("spec.cluster.role"), "{said}");
        assert!(!said.contains("token-A"), "{said}");
    }

    /// ITEM-76: a deregistered node has no pinned key, so attesting again
    /// is a new admission.
    #[tokio::test]
    async fn deregistered_node_needs_a_new_admission() {
        let (node, challenge_repo, peers, uc) = admitted_worker().await;
        peers.deregister(&node, "graceful shutdown").await.unwrap();

        let err = uc
            .execute(worker_req(node, NodeRole::Worker, PINNED_KEY, "token-A"))
            .await
            .expect_err("a deregistered node re-presenting its redeemed token must be refused");
        assert!(format!("{err}").contains("already redeemed"), "{err}");
        assert!(challenge_repo.saved.lock().is_empty());
    }

    /// zaru ITEM-1839 (ADR-061, Update of 2026-12-23): a decommissioned node
    /// is refused, whether it attests with its pinned key or a new enrolment
    /// token, and the token is not used up.
    #[tokio::test]
    async fn a_decommissioned_node_is_refused_and_keeps_its_enrolment_token() {
        let node = NodeId(Uuid::new_v4());
        let challenge_repo = Arc::new(InMemoryChallengeRepo {
            saved: Mutex::new(HashMap::new()),
        });
        let enrolment_repo = Arc::new(InMemoryEnrolmentRepo {
            bound_node: node,
            redeemed_tokens: Mutex::new(Default::default()),
        });
        let (_, _, peers, _) = admitted_worker().await;
        let mut pinned = peers.peers.lock()[0].clone();
        pinned.node_id = node;
        peers.peers.lock().push(pinned);
        let attest = |status| {
            AttestNodeUseCase::new(
                challenge_repo.clone(),
                enrolment_repo.clone(),
                peers.clone(),
                Arc::new(RegistryHolding(Some(status))),
            )
        };

        let other_key = [7u8; 32];
        for (key, token) in [(PINNED_KEY, ""), (other_key, "token-B")] {
            let refused = attest(RegistryStatus::Decommissioned)
                .execute(worker_req(node, NodeRole::Worker, key, token))
                .await
                .expect_err("a decommissioned node attested")
                .to_string();
            assert!(refused.contains("decommissioned"), "{refused}");
            assert!(refused.contains("recommission"), "{refused}");
        }
        assert!(challenge_repo.saved.lock().is_empty());

        attest(RegistryStatus::Pending)
            .execute(worker_req(node, NodeRole::Worker, other_key, "token-B"))
            .await
            .expect("the refused token still admits the node once it is recommissioned");
    }

    /// ITEM-76: the pinned-key path is unauthenticated until `ChallengeNode`,
    /// so it is held to the same caps on unredeemed challenges as Edge.
    #[tokio::test]
    async fn pinned_key_reattestation_is_capped_like_edge() {
        let (node, challenge_repo, _peers, uc) = admitted_worker().await;
        for i in 0..5 {
            uc.execute(worker_req(node, NodeRole::Worker, PINNED_KEY, ""))
                .await
                .unwrap_or_else(|e| panic!("re-attest {} within the cap must succeed: {e}", i + 1));
        }
        let err = uc
            .execute(worker_req(node, NodeRole::Worker, PINNED_KEY, ""))
            .await
            .expect_err("a sixth unredeemed re-attestation challenge must be refused");
        assert!(
            format!("{err}").contains("too many unredeemed challenges"),
            "{err}"
        );
        assert_eq!(challenge_repo.saved.lock().len(), 5);
    }
}
