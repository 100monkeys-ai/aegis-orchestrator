// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # gRPC Client for Cluster Coordination
//!
//! Implements the client side of the `NodeClusterService` protocol (ADR-059).
//! Handles the two-step attestation handshake, SEAL envelope wrapping with
//! Ed25519 signatures, and all authenticated lifecycle RPCs (register,
//! heartbeat, deregister).

use std::sync::Arc;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use ed25519_dalek::Signer;
use prost::Message;
use tonic::transport::Channel;

use crate::domain::cluster::NodeSecurityToken;
use crate::infrastructure::cluster::cluster_tls::{self, ClusterTls};

use crate::domain::cluster::NodeId;
use crate::infrastructure::aegis_cluster_proto::{
    node_cluster_service_client::NodeClusterServiceClient, AttestNodeRequest, ChallengeNodeRequest,
    DeregisterNodeInner, DeregisterNodeRequest, NodeCapabilities, NodeCommand, NodeHeartbeatInner,
    NodeHeartbeatRequest, NodeStatus, RegisterNodeInner, RegisterNodeRequest,
    SealNodeEnvelope as ProtoEnvelope,
};

/// gRPC client for inter-node cluster communication.
///
/// Wraps the generated `NodeClusterServiceClient` and adds SEAL envelope
/// signing using an Ed25519 keypair. The two-step attestation handshake
/// (`attest_and_challenge`) must complete before any authenticated RPC.
pub struct NodeClusterClient {
    endpoint: String,
    client: Option<NodeClusterServiceClient<Channel>>,
    signing_key: Arc<ed25519_dalek::SigningKey>,
    token: Arc<tokio::sync::RwLock<Option<String>>>,
    node_id: NodeId,
    tls: Option<ClusterTls>,
}

impl NodeClusterClient {
    pub fn new(
        endpoint: String,
        signing_key: Arc<ed25519_dalek::SigningKey>,
        node_id: NodeId,
    ) -> Self {
        Self {
            endpoint,
            client: None,
            signing_key,
            token: Arc::new(tokio::sync::RwLock::new(None)),
            node_id,
            tls: None,
        }
    }

    /// Dial the controller over mutual TLS (`spec.cluster.tls`).
    pub fn with_tls(mut self, tls: Option<ClusterTls>) -> Self {
        self.tls = tls;
        self
    }

    /// Establish a gRPC channel to the controller endpoint.
    pub async fn connect(&mut self) -> Result<()> {
        let channel = cluster_tls::endpoint(&self.endpoint, self.tls.as_ref())?
            .connect()
            .await
            .context("Failed to connect to cluster controller")?;
        self.client = Some(NodeClusterServiceClient::new(channel));
        Ok(())
    }

    /// Execute the two-step attestation handshake (AttestNode + ChallengeNode).
    ///
    /// On success the returned JWT is stored internally and used to sign all
    /// subsequent authenticated RPCs.
    pub async fn attest_and_challenge(
        &mut self,
        role: i32,
        public_key: Vec<u8>,
        capabilities: NodeCapabilities,
        grpc_address: String,
        enrolment_token: String,
    ) -> Result<String> {
        let node_id_str = self.node_id.0.to_string();
        let signing_key = self.signing_key.clone();
        let client = self.client_mut()?;

        // Step 1: AttestNode -- present identity, receive challenge nonce.
        // Audit 002 §4.9: a single-use cluster enrolment token bound to this
        // node_id is required on the controller side for non-edge roles.
        let attest_resp = client
            .attest_node(tonic::Request::new(AttestNodeRequest {
                node_id: node_id_str.clone(),
                role,
                public_key,
                capabilities: Some(capabilities),
                grpc_address,
                enrolment_token,
            }))
            .await
            .context("AttestNode RPC failed")?
            .into_inner();

        // Step 2: Sign the nonce and send ChallengeNode
        let signature = signing_key.sign(&attest_resp.challenge_nonce);

        let challenge_resp = client
            .challenge_node(tonic::Request::new(ChallengeNodeRequest {
                challenge_id: attest_resp.challenge_id,
                node_id: node_id_str,
                challenge_signature: signature.to_bytes().to_vec(),
                // ADR-117: this client path is for worker/hybrid attestation;
                // edge daemons attest through the daemon binary.
                bootstrap_proof: None,
            }))
            .await
            .context("ChallengeNode RPC failed")?
            .into_inner();

        let token = challenge_resp.node_security_token;
        *self.token.write().await = Some(token.clone());

        Ok(token)
    }

    /// Refresh the `NodeSecurityToken` of a node the controller already
    /// admitted (ADR-059 §2.2; aegis-architecture ITEM-76).
    ///
    /// The cluster enrolment token is single-use and was redeemed at
    /// admission, so a refresh presents none: the controller challenges the
    /// re-attestation against the Ed25519 key it pinned on this node's peer
    /// row, and this client signs the nonce with its own key. A node with no
    /// peer row, or whose key is not the pinned one, is refused as an
    /// admission without a token.
    pub async fn refresh_token(
        &mut self,
        role: i32,
        capabilities: NodeCapabilities,
        grpc_address: String,
    ) -> Result<String> {
        let public_key = self.signing_key.verifying_key().to_bytes().to_vec();
        self.attest_and_challenge(role, public_key, capabilities, grpc_address, String::new())
            .await
    }

    /// Register this node's capabilities with the cluster controller.
    ///
    /// Must be called after a successful `attest_and_challenge`.
    pub async fn register(
        &mut self,
        capabilities: NodeCapabilities,
        grpc_address: String,
    ) -> Result<String> {
        let inner = RegisterNodeInner {
            node_id: self.node_id.0.to_string(),
            capabilities: Some(capabilities),
            grpc_address,
        };
        let inner_bytes = inner.encode_to_vec();
        let envelope = self.wrap_in_envelope(&inner_bytes).await?;

        let resp = self
            .client_mut()?
            .register_node(tonic::Request::new(RegisterNodeRequest {
                envelope: Some(envelope),
            }))
            .await
            .context("RegisterNode RPC failed")?
            .into_inner();

        if !resp.accepted {
            bail!("RegisterNode rejected: {}", resp.message);
        }

        Ok(resp.cluster_id)
    }

    /// Send a periodic heartbeat to the controller: the percentage of its CPUs
    /// in use, not a number when that is not known, its runs at work, and
    /// whether it obeys a drain.
    ///
    /// Returns any pending commands the controller wants this node to execute.
    pub async fn heartbeat(
        &mut self,
        cpu_utilization: f64,
        active_executions: u32,
        draining: bool,
    ) -> Result<Vec<NodeCommand>> {
        let status = if draining {
            NodeStatus::Draining
        } else {
            NodeStatus::Active
        };
        let inner = NodeHeartbeatInner {
            node_id: self.node_id.0.to_string(),
            status: status.into(),
            active_executions,
            available_memory_gb: 0,
            cpu_utilization_percent: cpu_utilization as f32,
        };
        let inner_bytes = inner.encode_to_vec();
        let envelope = self.wrap_in_envelope(&inner_bytes).await?;

        let resp = self
            .client_mut()?
            .heartbeat(tonic::Request::new(NodeHeartbeatRequest {
                envelope: Some(envelope),
            }))
            .await
            .context("Heartbeat RPC failed")?
            .into_inner();

        Ok(resp.pending_commands)
    }

    /// Gracefully deregister this node from the cluster.
    pub async fn deregister(&mut self, reason: String) -> Result<bool> {
        let inner = DeregisterNodeInner {
            node_id: self.node_id.0.to_string(),
            reason,
        };
        let inner_bytes = inner.encode_to_vec();
        let envelope = self.wrap_in_envelope(&inner_bytes).await?;

        let resp = self
            .client_mut()?
            .deregister_node(tonic::Request::new(DeregisterNodeRequest {
                envelope: Some(envelope),
            }))
            .await
            .context("DeregisterNode RPC failed")?
            .into_inner();

        Ok(resp.accepted)
    }

    /// Returns the expiry time of the current `NodeSecurityToken`, if one is held
    /// and its claims can be decoded.
    pub async fn token_expires_at(&self) -> Option<DateTime<Utc>> {
        let guard = self.token.read().await;
        let raw = guard.as_ref()?;
        let nst = NodeSecurityToken(raw.as_str().into());
        let claims = nst.claims().ok()?;
        DateTime::from_timestamp(claims.exp, 0)
    }

    // ── Private helpers ──────────────────────────────────────────────────

    /// Build an `SealNodeEnvelope` around an already-serialised payload.
    async fn wrap_in_envelope(&self, payload: &[u8]) -> Result<ProtoEnvelope> {
        let token = self.token.read().await;
        let token_str = token
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No security token -- call attest_and_challenge first"))?
            .clone();

        Ok(crate::infrastructure::cluster::node_envelope::seal(
            &self.signing_key,
            token_str,
            payload.to_vec(),
        ))
    }

    /// Return a mutable reference to the connected client, or error if not connected.
    fn client_mut(&mut self) -> Result<&mut NodeClusterServiceClient<Channel>> {
        self.client
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("Not connected -- call connect() first"))
    }
}
