// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 §C — mint a short-lived enrollment JWT.
//!
//! The token is signed by the same OpenBao Transit key path that signs
//! NodeSecurityTokens. Validity is 15 minutes; one-time-use is enforced
//! server-side by the `enrollment_tokens` table at redemption.

use anyhow::Result;
use async_trait::async_trait;
use base64::Engine;
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tonic::metadata::MetadataValue;
use tonic::transport::{Channel, Endpoint};
use uuid::Uuid;

use crate::domain::edge_enrollment::{MachineChoice, TokenIssuedBy};
use crate::domain::secrets::{SecretStore, SensitiveString};
use crate::domain::shared_kernel::TenantId;
use crate::infrastructure::aegis_cluster_proto::{
    node_cluster_service_client::NodeClusterServiceClient, IssueEnrollmentTokenRequest,
};
use crate::infrastructure::cluster::call_attestation::{CallAttestation, CallAttestor};

/// OpenBao Transit signing key name for edge enrollment tokens.
///
/// MUST match the policy granted to the `relay-coordinator` AppRole in
/// `aegis-platform-deployment/scripts/bootstrap-openbao.sh`
/// (`transit/sign/edge-enrollment-token`). Pinned as a constant so a
/// regression test can assert the wiring at compile-time references this
/// exact name and not a stale literal like `aegis-node-controller-key`.
pub const EDGE_ENROLLMENT_SIGNING_KEY: &str = "edge-enrollment-token";

/// The door of a person's own sign-in on Zaru's Edge Hosts page, the one place
/// where something is chosen for a machine (DEC-117 clause 10).
const CHOOSING_DOOR: &str = "own_sign_in";

/// Behavior contract for issuing edge enrollment tokens.
///
/// ADR-117 SaaS topology splits signing capability: only the
/// `relay-coordinator` AppRole has the OpenBao policy to sign on
/// `transit/sign/edge-enrollment-token`. The core orchestrator (running
/// alongside a Relay Coordinator pod) MUST proxy enrollment-token requests
/// to the Relay over the trusted in-pod network rather than attempt to
/// sign locally.
///
/// Two impls exist:
/// * [`IssueEnrollmentToken`] — local signer, used by Relay Coordinator,
///   Hybrid (single-node), and Controller-without-relay-peer deployments.
/// * [`RelayGrpcEnrollmentTokenIssuer`] — gRPC client used by Controller
///   deployments configured with a `relay_coordinator_endpoint`. Calls
///   `NodeClusterService.IssueEnrollmentToken` on the Relay over the
///   trusted in-pod network.
#[async_trait]
pub trait EnrollmentTokenIssuer: Send + Sync {
    async fn issue(
        &self,
        tenant_id: &TenantId,
        issued_to_sub: &str,
        caller: EnrollmentCaller<'_>,
    ) -> Result<IssuedEnrollmentToken>;
}

/// Who asks for an enrollment token, as the relay coordinator is shown.
/// Its `Debug` never prints a bearer token.
#[derive(Clone, Copy)]
pub enum EnrollmentCaller<'a> {
    /// A REST caller, with their own bearer token.
    Bearer(&'a str),
    /// An MCP call or a workflow run: no person's token, the orchestrator's
    /// SEAL attestation of the call instead (ADR-157 D12).
    Attested(&'a CallAttestation),
    /// A caller that presented nothing. A local signer issues; the relay
    /// refuses.
    Unauthenticated,
}

impl std::fmt::Debug for EnrollmentCaller<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => f.write_str("Bearer([REDACTED])"),
            Self::Attested(a) => f.debug_tuple("Attested").field(a).finish(),
            Self::Unauthenticated => f.write_str("Unauthenticated"),
        }
    }
}

/// Output of [`EnrollmentTokenIssuer::issue`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuedEnrollmentToken {
    /// The enrolment JWT, a bearer credential. Prints redacted.
    pub token: SensitiveString,
    pub expires_at: chrono::DateTime<Utc>,
    /// Endpoint the daemon should connect to (host:port). Echoed in the JWT
    /// `cep` claim so the CLI doesn't need a separate `--endpoint` flag.
    pub controller_endpoint: String,
    /// Pre-rendered QR payload (`aegis edge enroll <token>`). Carries the
    /// token, so it prints redacted too.
    pub qr_payload: SensitiveString,
    /// Copy-pasteable shell command for the operator. Carries the token.
    pub command_hint: SensitiveString,
}

#[derive(Serialize)]
struct Claims {
    tid: String,
    sub: String,
    jti: Uuid,
    exp: i64,
    nbf: i64,
    aud: &'static str,
    iss: String,
    cep: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    issued_by: Option<TokenIssuedBy>,
    #[serde(flatten)]
    machine: MachineChoice,
}

#[derive(Serialize)]
struct JwtHeader {
    alg: &'static str,
    typ: &'static str,
}

pub struct IssueEnrollmentToken {
    secret_store: Arc<dyn SecretStore>,
    /// JWT issuer (controller URL or SaaS issuer URL).
    issuer: String,
    /// Endpoint advertised in the token's `cep` claim.
    controller_endpoint: String,
    /// OpenBao Transit signing key path used for NodeSecurityTokens.
    signing_key_path: String,
}

impl IssueEnrollmentToken {
    pub fn new(
        secret_store: Arc<dyn SecretStore>,
        issuer: String,
        controller_endpoint: String,
        signing_key_path: String,
    ) -> Self {
        Self {
            secret_store,
            issuer,
            controller_endpoint,
            signing_key_path,
        }
    }

    /// Direct signing path. Use this when this process holds the
    /// signing capability. The trait method [`EnrollmentTokenIssuer::issue`]
    /// is the recommended entry point. `issued_by` is a caller the process
    /// has verified; the machine is recorded as enrolled by them, and as
    /// `machine` says.
    pub async fn issue(
        &self,
        tenant_id: &TenantId,
        issued_to_sub: &str,
        issued_by: Option<&TokenIssuedBy>,
        machine: &MachineChoice,
    ) -> Result<IssuedEnrollmentToken> {
        if !machine.is_none() && issued_by.is_none_or(|by| by.door != CHOOSING_DOOR) {
            anyhow::bail!(
                "a machine is registered for builds, and given labels, by a person on Zaru's Edge Hosts page"
            );
        }
        let now = Utc::now();
        let expires_at = now + Duration::minutes(15);
        let claims = Claims {
            tid: tenant_id.as_str().to_string(),
            sub: issued_to_sub.to_string(),
            jti: Uuid::new_v4(),
            exp: expires_at.timestamp(),
            nbf: now.timestamp(),
            aud: "edge-enrollment",
            iss: self.issuer.clone(),
            cep: self.controller_endpoint.clone(),
            issued_by: issued_by.cloned(),
            machine: machine.clone(),
        };
        let header = JwtHeader {
            alg: "RS256",
            typ: "JWT",
        };
        let h_json = serde_json::to_vec(&header)?;
        let c_json = serde_json::to_vec(&claims)?;
        let h_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&h_json);
        let c_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&c_json);
        let signing_input = format!("{h_b64}.{c_b64}");

        // OpenBao Transit returns `vault:vN:<base64>` — extract the signature
        // payload and re-encode as URL-safe-no-pad for the JWT third segment.
        let raw_sig = self
            .secret_store
            .transit_sign(&self.signing_key_path, signing_input.as_bytes())
            .await
            .map_err(|e| anyhow::anyhow!("transit_sign failed: {e}"))?;
        let sig_b64 = super::transit::parse_vault_signature(&raw_sig)
            .map_err(|e| anyhow::anyhow!("transit_sign parse: {e}"))?;
        // Vault transit's documented signature format is standard base64.
        // We decode it and re-encode as URL_SAFE_NO_PAD for the JWT signature
        // segment. We tolerate URL_SAFE_NO_PAD on input as a forward-compat
        // fallback in case a future transit version standardises on it.
        let sig_bytes = base64::engine::general_purpose::STANDARD
            .decode(sig_b64)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sig_b64))
            .map_err(|e| {
                anyhow::anyhow!(
                    "decode transit signature (tried STANDARD and URL_SAFE_NO_PAD): {e}"
                )
            })?;
        let s_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&sig_bytes);
        let token = format!("{signing_input}.{s_b64}");

        let cmd = SensitiveString::new(format!("aegis edge enroll {token}"));
        Ok(IssuedEnrollmentToken {
            token: SensitiveString::new(token),
            expires_at,
            controller_endpoint: self.controller_endpoint.clone(),
            qr_payload: cmd.clone(),
            command_hint: cmd,
        })
    }
}

#[async_trait]
impl EnrollmentTokenIssuer for IssueEnrollmentToken {
    async fn issue(
        &self,
        tenant_id: &TenantId,
        issued_to_sub: &str,
        caller: EnrollmentCaller<'_>,
    ) -> Result<IssuedEnrollmentToken> {
        // An attestation is this orchestrator's own word for the caller. A
        // bearer token is not verified here, so it names nobody.
        let (issued_by, machine) = match caller {
            EnrollmentCaller::Attested(a) => (
                Some(TokenIssuedBy {
                    caller: a.principal.clone(),
                    door: a.via.clone(),
                }),
                a.machine.clone(),
            ),
            EnrollmentCaller::Bearer(_) | EnrollmentCaller::Unauthenticated => {
                (None, MachineChoice::default())
            }
        };
        IssueEnrollmentToken::issue(
            self,
            tenant_id,
            issued_to_sub,
            issued_by.as_ref(),
            &machine,
        )
        .await
    }
}

/// gRPC client that forwards enrollment-token requests from a Controller
/// process to a co-located Relay Coordinator via
/// `NodeClusterService.IssueEnrollmentToken`.
///
/// ADR-117: only the `relay-coordinator` AppRole holds the OpenBao policy
/// `transit/sign/edge-enrollment-token`. In SaaS deployments the core
/// orchestrator pod sits alongside a separate `aegis-relay-coordinator` pod
/// reachable on the trusted Podman pod-network at port 50056. The user's
/// Bearer token is forwarded in the `authorization` metadata key and the
/// resolved tenant in `x-aegis-tenant` so the Relay's per-handler IAM
/// validation authenticates against the same `UserIdentity` /
/// `effective_tenant`. A call with no person's token (an MCP call, a
/// workflow run) carries this node's SEAL attestation instead, sealed by the
/// [`CallAttestor`] given with [`Self::with_attestor`] (ADR-157 D12).
pub struct RelayGrpcEnrollmentTokenIssuer {
    client: NodeClusterServiceClient<Channel>,
    attestor: Option<Arc<CallAttestor>>,
}

impl RelayGrpcEnrollmentTokenIssuer {
    /// Build a lazy-connected client against `endpoint` (e.g.
    /// `http://aegis-relay-coordinator:50056`). The TCP/HTTP2 connection is
    /// established on first RPC; constructor does not block on the network.
    pub fn connect_lazy(endpoint: impl Into<String>) -> Result<Self> {
        let ep = Endpoint::from_shared(endpoint.into())
            .map_err(|e| anyhow::anyhow!("invalid relay endpoint: {e}"))?
            .timeout(std::time::Duration::from_secs(10))
            .connect_timeout(std::time::Duration::from_secs(5));
        let channel = ep.connect_lazy();
        Ok(Self {
            client: NodeClusterServiceClient::new(channel),
            attestor: None,
        })
    }

    /// Seal attestations with this node's SEAL signing key. Without one, an
    /// attested call is refused here, before the relay is asked.
    pub fn with_attestor(mut self, attestor: Arc<CallAttestor>) -> Self {
        self.attestor = Some(attestor);
        self
    }

    /// Construct directly from an existing channel — primarily for tests
    /// using in-process tonic transports.
    pub fn from_channel(channel: Channel) -> Self {
        Self {
            client: NodeClusterServiceClient::new(channel),
            attestor: None,
        }
    }

    /// The request the relay is sent: the caller's credential and the
    /// tenant in its metadata.
    pub(crate) async fn request(
        &self,
        tenant_id: &TenantId,
        issued_to_sub: &str,
        caller: EnrollmentCaller<'_>,
    ) -> Result<tonic::Request<IssueEnrollmentTokenRequest>> {
        let mut req = tonic::Request::new(IssueEnrollmentTokenRequest {
            issued_to: issued_to_sub.to_string(),
        });
        match caller {
            EnrollmentCaller::Bearer(tok) => {
                let header = format!("Bearer {tok}");
                let value: MetadataValue<_> = header
                    .parse()
                    .map_err(|e| anyhow::anyhow!("invalid bearer token for metadata: {e}"))?;
                req.metadata_mut().insert("authorization", value);
            }
            EnrollmentCaller::Attested(attestation) => {
                if attestation.tenant != tenant_id.as_str()
                    || attestation.issued_to != issued_to_sub
                {
                    anyhow::bail!(
                        "the attestation issues to {} in {}, not {issued_to_sub} in {}",
                        attestation.issued_to,
                        attestation.tenant,
                        tenant_id.as_str()
                    );
                }
                let attestor = self.attestor.as_ref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "this node cannot attest the call to the relay: it has no SEAL signing key (it has not joined the cluster)"
                    )
                })?;
                attestor.attach(attestation, req.metadata_mut()).await?;
            }
            EnrollmentCaller::Unauthenticated => {}
        }
        let tenant_value: MetadataValue<_> = tenant_id
            .as_str()
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid tenant id for metadata: {e}"))?;
        req.metadata_mut().insert("x-aegis-tenant", tenant_value);
        Ok(req)
    }
}

#[async_trait]
impl EnrollmentTokenIssuer for RelayGrpcEnrollmentTokenIssuer {
    async fn issue(
        &self,
        tenant_id: &TenantId,
        issued_to_sub: &str,
        caller: EnrollmentCaller<'_>,
    ) -> Result<IssuedEnrollmentToken> {
        let req = self.request(tenant_id, issued_to_sub, caller).await?;
        let resp = self
            .client
            .clone()
            .issue_enrollment_token(req)
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "relay IssueEnrollmentToken failed ({:?}): {}",
                    s.code(),
                    s.message()
                )
            })?
            .into_inner();

        let expires_at = chrono::DateTime::parse_from_rfc3339(&resp.expires_at)
            .map_err(|e| anyhow::anyhow!("relay expires_at parse: {e}"))?
            .with_timezone(&Utc);
        Ok(IssuedEnrollmentToken {
            token: resp.token.into(),
            expires_at,
            controller_endpoint: resp.controller_endpoint,
            qr_payload: resp.qr_payload.into(),
            command_hint: resp.command_hint.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::secrets::{SecretStore, SecretsError, SensitiveString};

    /// The JSON of an issued enrolment token. Captured from the derived serde
    /// form while `token` was a `String`.
    const ISSUED_FIXTURE: &str = r#"{"token":"Mk7-enrolment-token-marker","expires_at":"2026-09-28T00:00:00Z","controller_endpoint":"relay.example.com:443","qr_payload":"aegis edge enroll Mk7-enrolment-token-marker","command_hint":"aegis edge enroll Mk7-enrolment-token-marker"}"#;

    #[test]
    fn issued_enrollment_token_debug_does_not_print_the_token() {
        let issued: IssuedEnrollmentToken = serde_json::from_str(ISSUED_FIXTURE).unwrap();
        let printed = format!("{issued:?}");
        // The token is in `token`, and again inside `qr_payload` and
        // `command_hint`.
        assert!(
            !printed.contains("Mk7-enrolment-token-marker"),
            "IssuedEnrollmentToken's Debug printed the token: {printed}"
        );
        assert!(
            printed.contains("relay.example.com:443"),
            "Debug lost the controller endpoint: {printed}"
        );
    }

    #[test]
    fn issued_enrollment_token_wire_form_is_unchanged() {
        let issued: IssuedEnrollmentToken = serde_json::from_str(ISSUED_FIXTURE).unwrap();
        assert_eq!(serde_json::to_string(&issued).unwrap(), ISSUED_FIXTURE);
    }
    use async_trait::async_trait;
    use std::collections::HashMap;

    struct MalformedTransitStore {
        raw: &'static str,
    }
    #[async_trait]
    impl SecretStore for MalformedTransitStore {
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

    /// Regression: ADR-117 OpenBao policy alignment. The signing key name
    /// MUST be `edge-enrollment-token` to match the policy granted to the
    /// `relay-coordinator` AppRole in `bootstrap-openbao.sh`. A previous
    /// bug used `aegis-node-controller-key`, causing OpenBao to return 403
    /// on every enrollment-token request from Zaru. This test pins the
    /// constant so any drift triggers a compile-time / test-time failure
    /// rather than a runtime 500.
    #[test]
    fn signing_key_constant_matches_openbao_policy() {
        assert_eq!(
            EDGE_ENROLLMENT_SIGNING_KEY, "edge-enrollment-token",
            "signing key name must match `transit/sign/edge-enrollment-token` \
             granted to the relay-coordinator AppRole — see \
             aegis-platform-deployment/scripts/bootstrap-openbao.sh"
        );
    }

    /// Regression: ADR-117 audit pass 3 SEV-2-C — `IssueEnrollmentToken::issue`
    /// must reject malformed Vault transit envelopes. Prior code silently
    /// fell through to base64-decode garbage.
    #[tokio::test]
    async fn issue_rejects_malformed_transit_signature() {
        use crate::domain::shared_kernel::TenantId;
        use std::sync::Arc;

        for malformed in ["justbase64", "vault::abc", "vault:notv:abc", "vault:v1:"] {
            let svc = IssueEnrollmentToken::new(
                Arc::new(MalformedTransitStore { raw: malformed }),
                "issuer".to_string(),
                "endpoint".to_string(),
                "transit/keys/test".to_string(),
            );
            let tenant = TenantId::new("t-test").unwrap();
            let err = svc
                .issue(&tenant, "operator", None, &MachineChoice::default())
                .await
                .expect_err(&format!("expected error for malformed input {malformed:?}"));
            let msg = format!("{err}");
            assert!(
                msg.contains("transit_sign parse")
                    || msg.contains("unexpected transit_sign format"),
                "unexpected error for {malformed:?}: {msg}"
            );
        }
    }

    fn claims_of(token: &SensitiveString) -> serde_json::Value {
        let claims = token.expose().split('.').nth(1).expect("a JWT").to_string();
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(claims)
            .expect("base64 claims");
        serde_json::from_slice(&bytes).expect("JSON claims")
    }

    /// zaru ITEM-907: the token carries who had it issued beside the name
    /// typed for the machine, and names nobody where the caller was not
    /// verified.
    #[tokio::test]
    async fn a_token_carries_its_verified_caller_beside_the_machines_name() {
        use crate::infrastructure::cluster::call_attestation::ISSUE_ENROLLMENT_TOKEN_METHOD;

        let svc = IssueEnrollmentToken::new(
            Arc::new(MalformedTransitStore {
                raw: "vault:v1:c2ln",
            }),
            "issuer".to_string(),
            "endpoint".to_string(),
            "transit/keys/test".to_string(),
        );
        let tenant = TenantId::new("t-test").unwrap();
        let attestation = CallAttestation::new(
            "person-1",
            "seal_session",
            "a-session",
            &tenant,
            ISSUE_ENROLLMENT_TOKEN_METHOD,
            "web-1",
        );
        let issued = EnrollmentTokenIssuer::issue(
            &svc,
            &tenant,
            "web-1",
            EnrollmentCaller::Attested(&attestation),
        )
        .await
        .expect("a token");
        let claims = claims_of(&issued.token);
        assert_eq!(claims["sub"], "web-1");
        assert_eq!(
            claims["issued_by"],
            serde_json::json!({ "caller": "person-1", "door": "seal_session" })
        );

        for unverified in [
            EnrollmentCaller::Bearer("not-verified-here"),
            EnrollmentCaller::Unauthenticated,
        ] {
            let issued = EnrollmentTokenIssuer::issue(&svc, &tenant, "web-1", unverified)
                .await
                .expect("a token");
            assert!(claims_of(&issued.token).get("issued_by").is_none());
        }
    }

    /// DEC-117 clause 10: what a person chose on the page is signed into the
    /// token. A request by any other door gets a token that chooses nothing.
    #[tokio::test]
    async fn a_token_carries_what_was_chosen_on_the_page_for_the_machine() {
        use crate::domain::edge::EnrollmentTokenClaims;
        use crate::infrastructure::cluster::call_attestation::ISSUE_ENROLLMENT_TOKEN_METHOD;

        let svc = IssueEnrollmentToken::new(
            Arc::new(MalformedTransitStore {
                raw: "vault:v1:c2ln",
            }),
            "issuer".to_string(),
            "endpoint".to_string(),
            "transit/keys/test".to_string(),
        );
        let tenant = TenantId::new("t-test").unwrap();
        let chosen = MachineChoice::new(true, vec!["linux".into(), "gpu".into()]).unwrap();
        let attested = |door: &str, machine: MachineChoice| {
            CallAttestation::new(
                "person-1",
                door,
                "a-session",
                &tenant,
                ISSUE_ENROLLMENT_TOKEN_METHOD,
                "web-1",
            )
            .for_machine(machine)
        };

        let page = attested("own_sign_in", chosen.clone());
        let caller = EnrollmentCaller::Attested(&page);
        let issued = EnrollmentTokenIssuer::issue(&svc, &tenant, "web-1", caller)
            .await
            .expect("a token");
        let claims = claims_of(&issued.token);
        assert_eq!(claims["runs_builds"], true, "{claims}");
        assert_eq!(claims["labels"], serde_json::json!(["linux", "gpu"]));
        let read: EnrollmentTokenClaims = serde_json::from_value(claims).unwrap();
        assert_eq!(read.machine, chosen);

        let labels_only = MachineChoice::new(false, vec!["linux".into()]).unwrap();
        for door in ["seal_session", "workflow_run"] {
            for machine in [&chosen, &labels_only] {
                let other = attested(door, machine.clone());
                let caller = EnrollmentCaller::Attested(&other);
                let refused = EnrollmentTokenIssuer::issue(&svc, &tenant, "web-1", caller).await;
                assert!(refused.is_err(), "{door}: {machine:?}");
            }
            let plain = attested(door, MachineChoice::default());
            let caller = EnrollmentCaller::Attested(&plain);
            let issued = EnrollmentTokenIssuer::issue(&svc, &tenant, "web-1", caller)
                .await
                .expect("a token");
            let claims = claims_of(&issued.token);
            assert!(claims.get("runs_builds").is_none(), "{claims}");
            assert!(claims.get("labels").is_none(), "{claims}");
        }
    }

    /// Regression: ADR-117 SaaS topology over gRPC. The Relay client MUST
    /// invoke `NodeClusterService.IssueEnrollmentToken` and forward the
    /// caller's Bearer token in the `authorization` metadata key plus the
    /// resolved tenant slug in `x-aegis-tenant` — these are the metadata
    /// keys the Relay's per-handler `validate_grpc_request` reads.
    ///
    /// Replaces the prior REST-proxy test
    /// `relay_proxy_forwards_bearer_and_tenant_to_v1_path`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relay_grpc_client_forwards_bearer_and_tenant() {
        use crate::infrastructure::aegis_cluster_proto::{
            node_cluster_service_server::{NodeClusterService, NodeClusterServiceServer},
            AttestNodeRequest, AttestNodeResponse, ChallengeNodeRequest, ChallengeNodeResponse,
            DeregisterNodeRequest, DeregisterNodeResponse, EdgeCommand, EdgeEvent,
            ForwardExecutionRequest, IssueEnrollmentTokenResponse, ListPeersRequest,
            ListPeersResponse, NodeHeartbeatRequest, NodeHeartbeatResponse, PushConfigRequest,
            PushConfigResponse, RegisterNodeRequest, RegisterNodeResponse, RotateEdgeKeyRequest,
            RotateEdgeKeyResponse, RouteExecutionRequest, RouteExecutionResponse,
            SyncConfigRequest, SyncConfigResponse,
        };
        use std::pin::Pin;
        use std::sync::Mutex;
        use tokio_stream::Stream;
        use tonic::{transport::Server, Request, Response, Status, Streaming};

        type CapturedRequest = (Option<String>, Option<String>, IssueEnrollmentTokenRequest);
        struct CapturingService {
            captured: Arc<Mutex<Option<CapturedRequest>>>,
        }
        #[tonic::async_trait]
        impl NodeClusterService for CapturingService {
            async fn issue_enrollment_token(
                &self,
                request: Request<IssueEnrollmentTokenRequest>,
            ) -> Result<Response<IssueEnrollmentTokenResponse>, Status> {
                let auth = request
                    .metadata()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let tenant = request
                    .metadata()
                    .get("x-aegis-tenant")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let inner = request.into_inner();
                *self.captured.lock().unwrap() = Some((auth, tenant, inner));
                Ok(Response::new(IssueEnrollmentTokenResponse {
                    token: "stub-token".into(),
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    controller_endpoint: "relay.myzaru.com:443".into(),
                    qr_payload: "aegis edge enroll stub-token".into(),
                    command_hint: "aegis edge enroll stub-token".into(),
                }))
            }
            // Unused RPCs — return Unimplemented.
            async fn attest_node(
                &self,
                _: Request<AttestNodeRequest>,
            ) -> Result<Response<AttestNodeResponse>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn challenge_node(
                &self,
                _: Request<ChallengeNodeRequest>,
            ) -> Result<Response<ChallengeNodeResponse>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn register_node(
                &self,
                _: Request<RegisterNodeRequest>,
            ) -> Result<Response<RegisterNodeResponse>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn heartbeat(
                &self,
                _: Request<NodeHeartbeatRequest>,
            ) -> Result<Response<NodeHeartbeatResponse>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn deregister_node(
                &self,
                _: Request<DeregisterNodeRequest>,
            ) -> Result<Response<DeregisterNodeResponse>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn route_execution(
                &self,
                _: Request<RouteExecutionRequest>,
            ) -> Result<Response<RouteExecutionResponse>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn forward_execution(
                &self,
                _: Request<ForwardExecutionRequest>,
            ) -> Result<
                Response<crate::infrastructure::aegis_cluster_proto::ForwardExecutionResponse>,
                Status,
            > {
                Err(Status::unimplemented(""))
            }
            async fn sync_config(
                &self,
                _: Request<SyncConfigRequest>,
            ) -> Result<Response<SyncConfigResponse>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn push_config(
                &self,
                _: Request<PushConfigRequest>,
            ) -> Result<Response<PushConfigResponse>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn list_peers(
                &self,
                _: Request<ListPeersRequest>,
            ) -> Result<Response<ListPeersResponse>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn probe(
                &self,
                _: Request<crate::infrastructure::aegis_cluster_proto::ProbeRequest>,
            ) -> Result<Response<crate::infrastructure::aegis_cluster_proto::ProbeResponse>, Status>
            {
                Err(Status::unimplemented(""))
            }
            async fn fence(
                &self,
                _: Request<crate::infrastructure::aegis_cluster_proto::FenceRequest>,
            ) -> Result<Response<crate::infrastructure::aegis_cluster_proto::FenceResponse>, Status>
            {
                Err(Status::unimplemented(""))
            }

            async fn cancel_execution(
                &self,
                _r: tonic::Request<
                    crate::infrastructure::aegis_cluster_proto::CancelExecutionRequest,
                >,
            ) -> Result<
                tonic::Response<
                    crate::infrastructure::aegis_cluster_proto::CancelExecutionResponse,
                >,
                tonic::Status,
            > {
                Err(tonic::Status::unimplemented("cancel_execution"))
            }
            type StreamClusterEventsStream = Pin<
                Box<
                    dyn Stream<
                            Item = Result<
                                crate::infrastructure::aegis_cluster_proto::ClusterEventEnvelope,
                                Status,
                            >,
                        > + Send,
                >,
            >;
            async fn stream_cluster_events(
                &self,
                _r: tonic::Request<
                    crate::infrastructure::aegis_cluster_proto::StreamClusterEventsRequest,
                >,
            ) -> Result<tonic::Response<Self::StreamClusterEventsStream>, tonic::Status>
            {
                Err(tonic::Status::unimplemented("stream_cluster_events"))
            }
            async fn invoke_edge_tool(
                &self,
                _r: tonic::Request<
                    crate::infrastructure::aegis_cluster_proto::InvokeEdgeToolRequest,
                >,
            ) -> Result<
                tonic::Response<crate::infrastructure::aegis_cluster_proto::InvokeEdgeToolResponse>,
                tonic::Status,
            > {
                Err(tonic::Status::unimplemented("invoke_edge_tool"))
            }
            async fn cancel_fleet_command(
                &self,
                _r: tonic::Request<
                    crate::infrastructure::aegis_cluster_proto::CancelFleetCommandRequest,
                >,
            ) -> Result<
                tonic::Response<
                    crate::infrastructure::aegis_cluster_proto::CancelFleetCommandResponse,
                >,
                tonic::Status,
            > {
                Err(tonic::Status::unimplemented("cancel_fleet_command"))
            }
            type ConnectEdgeStream =
                Pin<Box<dyn Stream<Item = Result<EdgeCommand, Status>> + Send>>;
            async fn connect_edge(
                &self,
                _: Request<Streaming<EdgeEvent>>,
            ) -> Result<Response<Self::ConnectEdgeStream>, Status> {
                Err(Status::unimplemented(""))
            }
            async fn rotate_edge_key(
                &self,
                _: Request<RotateEdgeKeyRequest>,
            ) -> Result<Response<RotateEdgeKeyResponse>, Status> {
                Err(Status::unimplemented(""))
            }
        }

        // Loopback TCP transport — see tests/edge_mode_grpc.rs for the
        // canonical in-process tonic pattern. We bind 127.0.0.1:0 (with a
        // ::1 fallback) so concurrent test runs don't fight over a port.
        let captured = Arc::new(Mutex::new(None));
        let svc = CapturingService {
            captured: captured.clone(),
        };

        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(_) => tokio::net::TcpListener::bind("[::1]:0")
                .await
                .expect("loopback bind"),
        };
        let addr = listener.local_addr().expect("local_addr");
        let url = format!("http://{addr}");
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
            let _ = Server::builder()
                .add_service(NodeClusterServiceServer::new(svc))
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        let channel = Channel::from_shared(url)
            .unwrap()
            .connect()
            .await
            .expect("connect to in-process server");

        let issuer = RelayGrpcEnrollmentTokenIssuer::from_channel(channel);
        let tenant = TenantId::new("t-consumer").unwrap();
        let issued = issuer
            .issue(&tenant, "alice", EnrollmentCaller::Bearer("caller-jwt"))
            .await
            .expect("rpc must succeed");

        assert_eq!(issued.token.expose(), "stub-token");
        assert_eq!(issued.controller_endpoint, "relay.myzaru.com:443");

        let (auth, tenant_meta, inner) = captured
            .lock()
            .unwrap()
            .clone()
            .expect("server must have observed the call");
        assert_eq!(
            auth.as_deref(),
            Some("Bearer caller-jwt"),
            "Bearer token must propagate over the metadata `authorization` key"
        );
        assert_eq!(
            tenant_meta.as_deref(),
            Some("t-consumer"),
            "tenant slug must propagate over `x-aegis-tenant`"
        );
        assert_eq!(inner.issued_to, "alice");

        let _ = shutdown_tx.send(());
    }
}
