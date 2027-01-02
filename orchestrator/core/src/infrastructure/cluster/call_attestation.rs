// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # SEAL call attestations (ADR-157 D12, Update 2026-12-05 R1 to R4)
//!
//! An MCP call or a workflow run holds no person's bearer token: the SEAL
//! session or the run authorised it. When such a call needs the relay
//! coordinator to issue an enrollment token, the orchestrator attests the
//! call instead: the principal, the SEAL session or run, the tenant, the
//! method, an expiry at most [`MAX_LIFETIME`] away and a single-use nonce,
//! sealed in a `SealNodeEnvelope` with the orchestrator's own SEAL signing
//! key (the Ed25519 key whose public half it published in `cluster_nodes`
//! when it joined) and its `NodeSecurityToken`. The envelope travels in the
//! gRPC metadata key [`ATTESTATION_METADATA_KEY`], so the proto is unchanged.
//!
//! The relay admits a request only through [`admit`], deny by default:
//!
//! 1. an attestation present is the request's only credential, and it must
//!    open through the process's [`NodeEnvelopeVerifier`] (token signed by
//!    the cluster's Transit key, Ed25519 signature by the key the sealing
//!    node published, fresh, nonce never seen) against
//!    [`OrchestratorNodeKeys`], so only a controller or hybrid node's key
//!    answers;
//! 2. its token binds no tenant (an edge daemon's does);
//! 3. its claims name the envelope's own nonce, this method, an expiry not
//!    yet passed and at most [`MAX_LIFETIME`] after sealing, a tenant equal
//!    to the one the request names (if it names one), and the name the
//!    token is issued to (the host's display name; the principal is the
//!    person or run the call is made for, recorded, not compared);
//! 4. with no attestation, a bearer token sends the request down the IAM
//!    path; with neither, it is refused as unattested.
//!
//! Every refusal carries its reason.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Duration, Utc};
use ed25519_dalek::SigningKey;
use prost::Message;
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use tonic::metadata::{BinaryMetadataValue, MetadataMap};

use crate::application::told::fault_sentence;
use crate::domain::cluster::{NodeClusterRepository, NodeId, NodeRole};
use crate::domain::edge_enrollment::MachineChoice;
use crate::domain::shared_kernel::TenantId;
use crate::infrastructure::aegis_cluster_proto::SealNodeEnvelope;
use crate::infrastructure::cluster::node_envelope::{
    self, EnvelopeError, NodeEnvelopeVerifier, NodeKeys, NONCE_LEN,
};
use crate::infrastructure::cluster::peer_transport::SelfIssuedToken;

/// The binary gRPC metadata key a sealed attestation travels in.
pub const ATTESTATION_METADATA_KEY: &str = "x-aegis-seal-attestation-bin";

/// The one method an attestation is issued for today.
pub const ISSUE_ENROLLMENT_TOKEN_METHOD: &str =
    "/aegis.cluster.v1.NodeClusterService/IssueEnrollmentToken";

/// The longest an attestation may live, from sealing to expiry.
pub const MAX_LIFETIME: Duration = Duration::seconds(60);

/// The orchestrator's attestation of one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallAttestation {
    /// The person (their `sub`) or `execution:<id>` the call is made for.
    pub principal: String,
    /// `seal_session` for an MCP call, `workflow_run` for a run.
    pub via: String,
    /// The SEAL session's execution or the run.
    pub reference: String,
    /// The tenant the call acts in.
    pub tenant: String,
    /// The full gRPC method the attestation admits.
    pub method: String,
    /// Unix milliseconds after which the attestation admits nothing.
    pub expires_at_ms: i64,
    /// Lowercase hex of [`NONCE_LEN`] random bytes, used once.
    pub nonce: String,
    /// The name the token is issued to: the request's `issued_to`, which
    /// becomes the enrolled host's display name. The principal is who asks;
    /// this is what they asked for.
    pub issued_to: String,
    /// What they chose for that machine.
    #[serde(default, skip_serializing_if = "MachineChoice::is_none")]
    pub machine: MachineChoice,
}

impl CallAttestation {
    /// Attest a call now, for `method`, with a fresh nonce and the longest
    /// lifetime allowed.
    pub fn new(
        principal: &str,
        via: &str,
        reference: &str,
        tenant: &TenantId,
        method: &str,
        issued_to: &str,
    ) -> Self {
        let mut nonce = [0u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce);
        Self {
            principal: principal.to_string(),
            via: via.to_string(),
            reference: reference.to_string(),
            tenant: tenant.as_str().to_string(),
            method: method.to_string(),
            expires_at_ms: (Utc::now() + MAX_LIFETIME).timestamp_millis(),
            nonce: hex::encode(nonce),
            issued_to: issued_to.to_string(),
            machine: MachineChoice::default(),
        }
    }

    /// The same call, with what was chosen for the machine.
    pub fn for_machine(mut self, machine: MachineChoice) -> Self {
        self.machine = machine;
        self
    }
}

/// Seals attestations with this node's SEAL signing key and token.
pub struct CallAttestor {
    signing_key: Arc<SigningKey>,
    token: Arc<SelfIssuedToken>,
}

impl CallAttestor {
    pub fn new(signing_key: Arc<SigningKey>, token: Arc<SelfIssuedToken>) -> Self {
        Self { signing_key, token }
    }

    /// Seal `attestation` under its own nonce.
    pub async fn seal(&self, attestation: &CallAttestation) -> anyhow::Result<SealNodeEnvelope> {
        let nonce = hex::decode(&attestation.nonce)
            .map_err(|_| anyhow::anyhow!("the attestation's nonce is not hex"))?;
        if nonce.len() != NONCE_LEN {
            anyhow::bail!("the attestation's nonce is not {NONCE_LEN} bytes");
        }
        Ok(node_envelope::seal_with_nonce(
            &self.signing_key,
            self.token.token().await?,
            serde_json::to_vec(attestation)?,
            nonce,
        ))
    }

    /// Seal `attestation` into `metadata`.
    pub async fn attach(
        &self,
        attestation: &CallAttestation,
        metadata: &mut MetadataMap,
    ) -> anyhow::Result<()> {
        let envelope = self.seal(attestation).await?;
        metadata.insert_bin(
            ATTESTATION_METADATA_KEY,
            BinaryMetadataValue::from_bytes(&envelope.encode_to_vec()),
        );
        Ok(())
    }
}

/// The keys of the nodes that may attest a call: controllers and hybrids,
/// the nodes that run the orchestrator. A worker's key, or a node not in
/// `cluster_nodes`, answers nothing, so its envelope does not open.
pub struct OrchestratorNodeKeys(pub Arc<dyn NodeClusterRepository>);

#[async_trait]
impl NodeKeys for OrchestratorNodeKeys {
    async fn public_key(&self, node_id: &NodeId) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self
            .0
            .find_peer(node_id)
            .await?
            .filter(|p| matches!(p.role, NodeRole::Controller | NodeRole::Hybrid))
            .map(|p| p.public_key))
    }
}

/// Why a request was refused.
#[derive(Debug, thiserror::Error)]
pub enum AttestationRefusal {
    #[error("the request carries neither a bearer token nor a SEAL attestation")]
    Unattested,
    #[error("the SEAL attestation is not a sealed envelope")]
    Malformed,
    #[error("the SEAL attestation does not open: {0}")]
    Envelope(#[from] EnvelopeError),
    #[error("the SEAL attestation was sealed by an edge daemon, not the orchestrator")]
    NotTheOrchestrator,
    #[error("the SEAL attestation's claims do not decode")]
    Claims,
    #[error("the SEAL attestation names a nonce other than its envelope's")]
    NonceMismatch,
    #[error("the SEAL attestation is for {attested}, not {method}")]
    WrongMethod { attested: String, method: String },
    #[error("the SEAL attestation has expired")]
    Expired,
    #[error("the SEAL attestation lives longer than 60 seconds")]
    TooLong,
    #[error("the SEAL attestation's tenant {0:?} is not a tenant")]
    BadTenant(String),
    #[error("the SEAL attestation is for tenant {attested}, the request names {named}")]
    TenantMismatch { attested: String, named: String },
    #[error("the SEAL attestation issues to {attested}, the request issues to {issued_to}")]
    IssuedToMismatch { attested: String, issued_to: String },
}

impl From<AttestationRefusal> for tonic::Status {
    fn from(refusal: AttestationRefusal) -> Self {
        let message = format!("refused: {refusal}");
        match refusal {
            AttestationRefusal::Envelope(EnvelopeError::Unavailable(_)) => {
                tonic::Status::unavailable(fault_sentence("opening an attestation", &refusal))
            }
            AttestationRefusal::Envelope(EnvelopeError::BadStoredKey) => {
                tonic::Status::internal(message)
            }
            AttestationRefusal::WrongMethod { .. }
            | AttestationRefusal::TenantMismatch { .. }
            | AttestationRefusal::IssuedToMismatch { .. } => {
                tonic::Status::permission_denied(message)
            }
            _ => tonic::Status::unauthenticated(message),
        }
    }
}

/// An attestation that opened and holds.
#[derive(Debug, Clone)]
pub struct VerifiedAttestation {
    /// The orchestrator node that sealed it.
    pub node_id: NodeId,
    /// The attested tenant, the only one a token may be issued in.
    pub tenant: TenantId,
    pub claims: CallAttestation,
}

/// How a request was admitted.
#[derive(Debug)]
pub enum Admission {
    /// By the orchestrator's attestation.
    Attested(Box<VerifiedAttestation>),
    /// It carries a bearer token and no attestation: the IAM path decides.
    Bearer,
}

/// Admit a request for `method` issuing to `issued_to`, or refuse it with
/// its reason.
pub async fn admit(
    verifier: &NodeEnvelopeVerifier,
    keys: &dyn NodeKeys,
    metadata: &MetadataMap,
    method: &str,
    issued_to: &str,
) -> Result<Admission, AttestationRefusal> {
    let Some(raw) = metadata.get_bin(ATTESTATION_METADATA_KEY) else {
        return if metadata.get("authorization").is_some() {
            Ok(Admission::Bearer)
        } else {
            Err(AttestationRefusal::Unattested)
        };
    };
    let bytes = raw.to_bytes().map_err(|_| AttestationRefusal::Malformed)?;
    let envelope =
        SealNodeEnvelope::decode(&bytes[..]).map_err(|_| AttestationRefusal::Malformed)?;
    let token = verifier.open(&envelope, keys).await?;
    if token.tenant_id.is_some() {
        return Err(AttestationRefusal::NotTheOrchestrator);
    }
    let claims: CallAttestation =
        serde_json::from_slice(&envelope.payload).map_err(|_| AttestationRefusal::Claims)?;
    if hex::decode(&claims.nonce).ok().as_deref() != Some(&envelope.nonce[..]) {
        return Err(AttestationRefusal::NonceMismatch);
    }
    if claims.method != method {
        return Err(AttestationRefusal::WrongMethod {
            attested: claims.method,
            method: method.to_string(),
        });
    }
    if Utc::now().timestamp_millis() >= claims.expires_at_ms {
        return Err(AttestationRefusal::Expired);
    }
    if claims.expires_at_ms - envelope.issued_at_ms > MAX_LIFETIME.num_milliseconds() {
        return Err(AttestationRefusal::TooLong);
    }
    let tenant = TenantId::from_string(&claims.tenant)
        .map_err(|_| AttestationRefusal::BadTenant(claims.tenant.clone()))?;
    if let Some(named) = metadata.get("x-aegis-tenant") {
        let named = named.to_str().unwrap_or_default();
        if named != tenant.as_str() {
            return Err(AttestationRefusal::TenantMismatch {
                attested: tenant.as_str().to_string(),
                named: named.to_string(),
            });
        }
    }
    if claims.issued_to != issued_to {
        return Err(AttestationRefusal::IssuedToMismatch {
            attested: claims.issued_to,
            issued_to: issued_to.to_string(),
        });
    }
    Ok(Admission::Attested(Box::new(VerifiedAttestation {
        node_id: token.node_id,
        tenant,
        claims,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::cluster::node_token::NodeTokenIssuer;
    use crate::domain::secrets::{DomainDynamicSecret, SecretStore, SecretsError, SensitiveString};
    use base64::Engine;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;

    const KEY: &str = "call-attestation-test-key";

    /// A Transit stand-in that really verifies: a keyed digest under v1.
    struct KeyedTransit;

    #[async_trait]
    impl SecretStore for KeyedTransit {
        async fn read(
            &self,
            _: &str,
            _: &str,
        ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
            unimplemented!()
        }
        async fn write(
            &self,
            _: &str,
            _: &str,
            _: HashMap<String, SensitiveString>,
        ) -> Result<(), SecretsError> {
            unimplemented!()
        }
        async fn generate_dynamic(
            &self,
            _: &str,
            _: &str,
        ) -> Result<DomainDynamicSecret, SecretsError> {
            unimplemented!()
        }
        async fn renew_lease(
            &self,
            _: &str,
            _: std::time::Duration,
        ) -> Result<std::time::Duration, SecretsError> {
            unimplemented!()
        }
        async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
            unimplemented!()
        }
        async fn transit_sign(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
            let mac = Sha256::new()
                .chain_update(key.as_bytes())
                .chain_update(data)
                .finalize();
            Ok(format!(
                "vault:v1:{}",
                base64::engine::general_purpose::STANDARD.encode(mac)
            ))
        }
        async fn transit_verify(
            &self,
            key: &str,
            data: &[u8],
            signature: &str,
        ) -> Result<bool, SecretsError> {
            Ok(signature == self.transit_sign(key, data).await?)
        }
        async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
            unimplemented!()
        }
        async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
            unimplemented!()
        }
    }

    /// The keys the relay knows: each node's published key.
    struct Published(HashMap<NodeId, Vec<u8>>);

    #[async_trait]
    impl NodeKeys for Published {
        async fn public_key(&self, node_id: &NodeId) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(self.0.get(node_id).cloned())
        }
    }

    struct Fixture {
        verifier: NodeEnvelopeVerifier,
        keys: Published,
        orchestrator: CallAttestor,
        /// The orchestrator's token, but a key it never published.
        impostor: CallAttestor,
    }

    fn attestor(node: NodeId, key: &SigningKey) -> CallAttestor {
        let token = SelfIssuedToken::new(
            NodeTokenIssuer::new(Arc::new(KeyedTransit), KEY.to_string()),
            node,
            NodeRole::Hybrid,
            String::new(),
        );
        CallAttestor::new(Arc::new(key.clone()), Arc::new(token))
    }

    async fn edge_attestor(node: NodeId, key: &SigningKey, tenant: &str) -> EdgeAttestor {
        let claims = serde_json::json!({
            "sub": node.0.to_string(), "role": "edge", "cap_hash": "", "tid": tenant,
            "iat": Utc::now().timestamp(), "exp": Utc::now().timestamp() + 3600,
        });
        let token = NodeTokenIssuer::new(Arc::new(KeyedTransit), KEY.to_string())
            .issue(&claims)
            .await
            .unwrap();
        EdgeAttestor {
            key: key.clone(),
            token,
        }
    }

    /// Seals as an edge daemon would: a token that binds a tenant.
    struct EdgeAttestor {
        key: SigningKey,
        token: String,
    }

    impl EdgeAttestor {
        fn metadata(&self, attestation: &CallAttestation) -> MetadataMap {
            let envelope = node_envelope::seal_with_nonce(
                &self.key,
                self.token.clone(),
                serde_json::to_vec(attestation).unwrap(),
                hex::decode(&attestation.nonce).unwrap(),
            );
            let mut metadata = MetadataMap::new();
            metadata.insert_bin(
                ATTESTATION_METADATA_KEY,
                BinaryMetadataValue::from_bytes(&envelope.encode_to_vec()),
            );
            metadata
        }
    }

    fn fixture() -> (Fixture, NodeId, SigningKey) {
        let orchestrator_node = NodeId(uuid::Uuid::new_v4());
        let orchestrator_key = SigningKey::from_bytes(&[11u8; 32]);
        let edge_node = NodeId(uuid::Uuid::new_v4());
        let edge_key = SigningKey::from_bytes(&[12u8; 32]);
        let unpublished = SigningKey::from_bytes(&[13u8; 32]);
        let keys = Published(HashMap::from([
            (
                orchestrator_node,
                orchestrator_key.verifying_key().to_bytes().to_vec(),
            ),
            (edge_node, edge_key.verifying_key().to_bytes().to_vec()),
        ]));
        (
            Fixture {
                verifier: NodeEnvelopeVerifier::new(Arc::new(KeyedTransit), KEY.to_string()),
                keys,
                orchestrator: attestor(orchestrator_node, &orchestrator_key),
                impostor: attestor(orchestrator_node, &unpublished),
            },
            edge_node,
            edge_key,
        )
    }

    fn tenant() -> TenantId {
        TenantId::from_string("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap()
    }

    fn attestation(method: &str) -> CallAttestation {
        CallAttestation::new(
            "alice",
            "seal_session",
            "exec-1",
            &tenant(),
            method,
            "alice",
        )
    }

    async fn sealed(by: &CallAttestor, attestation: &CallAttestation) -> MetadataMap {
        let mut metadata = MetadataMap::new();
        by.attach(attestation, &mut metadata).await.unwrap();
        metadata
    }

    async fn admit_for(
        f: &Fixture,
        metadata: &MetadataMap,
    ) -> Result<Admission, AttestationRefusal> {
        admit(
            &f.verifier,
            &f.keys,
            metadata,
            ISSUE_ENROLLMENT_TOKEN_METHOD,
            "alice",
        )
        .await
    }

    #[tokio::test]
    async fn a_valid_attestation_is_admitted_in_its_tenant() {
        let (f, _, _) = fixture();
        let a = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD);
        let mut metadata = sealed(&f.orchestrator, &a).await;
        metadata.insert("x-aegis-tenant", tenant().as_str().parse().unwrap());
        match admit_for(&f, &metadata).await {
            Ok(Admission::Attested(v)) => {
                assert_eq!(v.tenant, tenant());
                assert_eq!(v.claims, a);
            }
            other => panic!("expected admission, got {other:?}"),
        }
    }

    /// What was chosen for the machine is attested with the call; an
    /// attestation that names no choice makes none.
    #[tokio::test]
    async fn an_attestation_keeps_what_was_chosen_for_the_machine() {
        let (f, _, _) = fixture();
        let chosen = MachineChoice::new(true, vec!["linux".to_string()]).unwrap();
        let a = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD).for_machine(chosen.clone());
        let metadata = sealed(&f.orchestrator, &a).await;
        match admit_for(&f, &metadata).await {
            Ok(Admission::Attested(v)) => assert_eq!(v.claims.machine, chosen),
            other => panic!("expected admission, got {other:?}"),
        }

        let plain = serde_json::to_value(attestation(ISSUE_ENROLLMENT_TOKEN_METHOD)).unwrap();
        assert!(plain.get("machine").is_none(), "{plain}");
        let read: CallAttestation = serde_json::from_value(plain).unwrap();
        assert!(read.machine.is_none());
    }

    #[tokio::test]
    async fn an_attestation_for_another_method_is_refused() {
        let (f, _, _) = fixture();
        let a = attestation("/aegis.cluster.v1.NodeClusterService/RotateEdgeKey");
        let metadata = sealed(&f.orchestrator, &a).await;
        let refused = admit_for(&f, &metadata).await;
        assert!(
            matches!(refused, Err(AttestationRefusal::WrongMethod { .. })),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn an_expired_attestation_is_refused() {
        let (f, _, _) = fixture();
        let mut a = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD);
        a.expires_at_ms = Utc::now().timestamp_millis() - 1;
        let metadata = sealed(&f.orchestrator, &a).await;
        let refused = admit_for(&f, &metadata).await;
        assert!(
            matches!(refused, Err(AttestationRefusal::Expired)),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn an_attestation_living_past_sixty_seconds_is_refused() {
        let (f, _, _) = fixture();
        let mut a = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD);
        a.expires_at_ms = (Utc::now() + Duration::minutes(10)).timestamp_millis();
        let metadata = sealed(&f.orchestrator, &a).await;
        let refused = admit_for(&f, &metadata).await;
        assert!(
            matches!(refused, Err(AttestationRefusal::TooLong)),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn a_replayed_attestation_is_refused() {
        let (f, _, _) = fixture();
        let a = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD);
        let metadata = sealed(&f.orchestrator, &a).await;
        assert!(matches!(
            admit_for(&f, &metadata).await,
            Ok(Admission::Attested(_))
        ));
        let replayed = admit_for(&f, &metadata).await;
        assert!(
            matches!(
                replayed,
                Err(AttestationRefusal::Envelope(EnvelopeError::Replayed))
            ),
            "{replayed:?}"
        );
        // Sealed again under the same nonce, it is still a replay.
        let resealed = sealed(&f.orchestrator, &a).await;
        let again = admit_for(&f, &resealed).await;
        assert!(
            matches!(
                again,
                Err(AttestationRefusal::Envelope(EnvelopeError::Replayed))
            ),
            "{again:?}"
        );
    }

    #[tokio::test]
    async fn a_wrongly_signed_attestation_is_refused() {
        let (f, _, _) = fixture();
        let a = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD);
        let metadata = sealed(&f.impostor, &a).await;
        let refused = admit_for(&f, &metadata).await;
        assert!(
            matches!(
                refused,
                Err(AttestationRefusal::Envelope(EnvelopeError::Signature))
            ),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn an_attestation_sealed_by_an_edge_daemon_is_refused() {
        let (f, edge_node, edge_key) = fixture();
        let edge = edge_attestor(edge_node, &edge_key, tenant().as_str()).await;
        let a = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD);
        let refused = admit_for(&f, &edge.metadata(&a)).await;
        assert!(
            matches!(refused, Err(AttestationRefusal::NotTheOrchestrator)),
            "{refused:?}"
        );
    }

    #[tokio::test]
    async fn an_attestation_is_refused_for_another_tenant_or_name() {
        let (f, _, _) = fixture();
        let a = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD);
        let mut metadata = sealed(&f.orchestrator, &a).await;
        metadata.insert("x-aegis-tenant", "t-someone-else".parse().unwrap());
        let refused = admit_for(&f, &metadata).await;
        assert!(
            matches!(refused, Err(AttestationRefusal::TenantMismatch { .. })),
            "{refused:?}"
        );

        let b = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD);
        let metadata = sealed(&f.orchestrator, &b).await;
        let refused = admit(
            &f.verifier,
            &f.keys,
            &metadata,
            ISSUE_ENROLLMENT_TOKEN_METHOD,
            "mallory",
        )
        .await;
        assert!(
            matches!(refused, Err(AttestationRefusal::IssuedToMismatch { .. })),
            "{refused:?}"
        );
    }

    #[test]
    fn a_fault_while_an_attestation_is_opened_is_told_in_one_sentence() {
        let fault = EnvelopeError::Unavailable("node key lookup: db-1 timed out".to_string());
        let status = tonic::Status::from(AttestationRefusal::from(fault));
        assert_eq!(status.code(), tonic::Code::Unavailable);
        assert!(status.message().contains("request id"), "{status}");
        assert!(!status.message().contains("db-1"), "{status}");
    }

    #[tokio::test]
    async fn an_unattested_request_is_refused_with_its_reason() {
        let (f, _, _) = fixture();
        let mut metadata = MetadataMap::new();
        metadata.insert("x-aegis-tenant", tenant().as_str().parse().unwrap());
        let refused = admit_for(&f, &metadata).await;
        assert!(
            matches!(refused, Err(AttestationRefusal::Unattested)),
            "{refused:?}"
        );
        let status = tonic::Status::from(refused.unwrap_err());
        assert_eq!(status.code(), tonic::Code::Unauthenticated);
        assert!(
            status
                .message()
                .contains("neither a bearer token nor a SEAL attestation"),
            "{}",
            status.message()
        );
    }

    #[tokio::test]
    async fn a_bearer_without_an_attestation_takes_the_iam_path() {
        let (f, _, _) = fixture();
        let mut metadata = MetadataMap::new();
        metadata.insert("authorization", "Bearer a-person".parse().unwrap());
        assert!(matches!(
            admit_for(&f, &metadata).await,
            Ok(Admission::Bearer)
        ));
    }

    fn relay_issuer(
    ) -> crate::application::edge::issue_enrollment_token::RelayGrpcEnrollmentTokenIssuer {
        crate::application::edge::issue_enrollment_token::RelayGrpcEnrollmentTokenIssuer::from_channel(
            tonic::transport::Endpoint::from_static("http://127.0.0.1:9").connect_lazy(),
        )
    }

    #[tokio::test]
    async fn the_relay_issuer_sends_an_attested_calls_attestation_and_the_relay_admits_it() {
        use crate::application::edge::issue_enrollment_token::EnrollmentCaller;
        let (f, _, _) = fixture();
        let issuer = relay_issuer().with_attestor(Arc::new(f.orchestrator));
        let a = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD);
        let request = issuer
            .request(&tenant(), "alice", EnrollmentCaller::Attested(&a))
            .await
            .unwrap();
        assert!(request.metadata().get("authorization").is_none());
        assert_eq!(
            request.metadata().get("x-aegis-tenant").unwrap(),
            tenant().as_str()
        );
        let f = Fixture {
            orchestrator: attestor(
                NodeId(uuid::Uuid::new_v4()),
                &SigningKey::from_bytes(&[1u8; 32]),
            ),
            ..f
        };
        match admit_for(&f, request.metadata()).await {
            Ok(Admission::Attested(v)) => assert_eq!(v.claims, a),
            other => panic!("expected admission, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_relay_issuer_refuses_to_send_an_attestation_it_cannot_seal_or_that_does_not_fit() {
        use crate::application::edge::issue_enrollment_token::EnrollmentCaller;
        let a = attestation(ISSUE_ENROLLMENT_TOKEN_METHOD);
        let unsealed = relay_issuer()
            .request(&tenant(), "alice", EnrollmentCaller::Attested(&a))
            .await;
        assert!(unsealed.is_err(), "no attestor, no attested request");

        let (f, _, _) = fixture();
        let issuer = relay_issuer().with_attestor(Arc::new(f.orchestrator));
        let other_tenant = TenantId::from_string("t-other").unwrap();
        assert!(issuer
            .request(&other_tenant, "alice", EnrollmentCaller::Attested(&a))
            .await
            .is_err());
        assert!(issuer
            .request(&tenant(), "mallory", EnrollmentCaller::Attested(&a))
            .await
            .is_err());
    }

    /// Regression (2026-12-12): a person enrolling a host names it, and the
    /// name is what the token is issued to; the attestation was refused
    /// unless the person and the name were one value.
    #[tokio::test]
    async fn a_person_attested_for_a_host_name_is_admitted_for_that_name_only() {
        use crate::application::edge::issue_enrollment_token::EnrollmentCaller;
        let (f, _, _) = fixture();
        let issuer = relay_issuer().with_attestor(Arc::new(f.orchestrator));
        let a = CallAttestation::new(
            "alice",
            "seal_session",
            "exec-1",
            &tenant(),
            ISSUE_ENROLLMENT_TOKEN_METHOD,
            "web-1",
        );
        let request = issuer
            .request(&tenant(), "web-1", EnrollmentCaller::Attested(&a))
            .await
            .expect("the attestation names the host the request issues to");
        assert!(issuer
            .request(&tenant(), "web-2", EnrollmentCaller::Attested(&a))
            .await
            .is_err());
        let f = Fixture {
            orchestrator: attestor(
                NodeId(uuid::Uuid::new_v4()),
                &SigningKey::from_bytes(&[1u8; 32]),
            ),
            ..f
        };
        let metadata = request.metadata();
        match admit(
            &f.verifier,
            &f.keys,
            metadata,
            ISSUE_ENROLLMENT_TOKEN_METHOD,
            "web-1",
        )
        .await
        {
            Ok(Admission::Attested(v)) => {
                assert_eq!(v.claims.principal, "alice");
                assert_eq!(v.claims.issued_to, "web-1");
            }
            other => panic!("expected admission, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_garbled_attestation_is_refused() {
        let (f, _, _) = fixture();
        let mut metadata = MetadataMap::new();
        metadata.insert_bin(
            ATTESTATION_METADATA_KEY,
            BinaryMetadataValue::from_bytes(b"\xff\xfe not an envelope"),
        );
        // A garbled attestation is refused even beside a bearer token.
        metadata.insert("authorization", "Bearer a-person".parse().unwrap());
        let refused = admit_for(&f, &metadata).await;
        assert!(refused.is_err(), "{refused:?}");
    }
}
