// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # `PlatformIdentity` and the platform listener (AEGIS ADR-171)
//!
//! `IssuePlatformCertificate` issues a platform service its certificate for
//! a CSR (Update U3, U4). The SAN is decided here, never read from the CSR:
//!
//! - a renewal comes over the caller's own mutual-TLS session, and the SAN
//!   is that session's (authorised against the table like any RPC);
//! - a first request, in Kubernetes, comes without a client certificate and
//!   carries the pod's service-account token: TokenReview names the account,
//!   and [`PlatformService::for_service_account`] maps it to a SAN.
//!
//! Without TokenReview (`spec.platform.first_certificates` is `volumes`), a
//! first certificate is never issued over the wire.

use std::sync::Arc;
use std::time::SystemTime;

use aegis_orchestrator_proto::aegis::execution_events::v1::execution_events_server::ExecutionEventsServer;
use aegis_orchestrator_proto::aegis::platform_identity::v1::platform_identity_server::{
    PlatformIdentity, PlatformIdentityServer,
};
use aegis_orchestrator_proto::aegis::platform_identity::v1::{
    IssuePlatformCertificateRequest, IssuePlatformCertificateResponse,
};
use tokio::net::TcpListener;
use tonic::{Request, Response, Status};

use super::execution_events::ExecutionEventsService;
use crate::infrastructure::platform_tls::ca::{CaError, PlatformCa};
use crate::infrastructure::platform_tls::token_review::ServiceAccountReviewer;
use crate::infrastructure::platform_tls::{
    authorize, listener, PlatformRpc, PlatformService, ServerIdentity,
};
use crate::infrastructure::seal::service::ServiceAttest;

const RPC: &str = "IssuePlatformCertificate";

fn refused(reason: String) -> Status {
    let message = format!("{RPC} refused: {reason}");
    tracing::warn!(rpc = RPC, "{message}");
    Status::permission_denied(message)
}

pub struct PlatformIdentityService {
    ca: Arc<PlatformCa>,
    reviewer: Option<Arc<dyn ServiceAccountReviewer>>,
}

impl PlatformIdentityService {
    /// `reviewer` is TokenReview where first certificates are issued over
    /// the wire (Kubernetes), none where they are written to volumes.
    pub fn new(ca: Arc<PlatformCa>, reviewer: Option<Arc<dyn ServiceAccountReviewer>>) -> Self {
        Self { ca, reviewer }
    }

    async fn first_certificate_service(&self, token: &str) -> Result<PlatformService, Status> {
        let Some(reviewer) = &self.reviewer else {
            return Err(refused(
                "a first certificate is not issued over the wire here: \
                 spec.platform.first_certificates writes each service's into its volume"
                    .to_string(),
            ));
        };
        let account = reviewer.review(token).await.map_err(|e| {
            tracing::error!(rpc = RPC, "{e}");
            Status::unavailable(e.to_string())
        })?;
        let Some(account) = account else {
            return Err(refused(
                "the service-account token is not authenticated".to_string(),
            ));
        };
        PlatformService::for_service_account(&account, reviewer.namespace()).ok_or_else(|| {
            refused(format!(
                "service account {account} is not in the platform table"
            ))
        })
    }
}

#[tonic::async_trait]
impl PlatformIdentity for PlatformIdentityService {
    async fn issue_platform_certificate(
        &self,
        request: Request<IssuePlatformCertificateRequest>,
    ) -> Result<Response<IssuePlatformCertificateResponse>, Status> {
        let has_session = request.peer_certs().is_some_and(|chain| !chain.is_empty());
        let service = match (has_session, &request.get_ref().service_account_token) {
            (true, Some(_)) => {
                return Err(Status::invalid_argument(
                    "a renewal over a platform session carries no service-account token",
                ))
            }
            (true, None) => authorize(PlatformRpc::IssuePlatformCertificate, &request)?,
            (false, Some(token)) => self.first_certificate_service(token).await?,
            (false, None) => {
                return Err(refused(
                    "the caller presented no client certificate and no service-account token"
                        .to_string(),
                ))
            }
        };
        let issued = self
            .ca
            .issue_for_csr(service, &request.get_ref().csr_der, SystemTime::now())
            .await
            .map_err(|e| match e {
                CaError::Request(_) => Status::invalid_argument(e.to_string()),
                _ => {
                    tracing::error!(rpc = RPC, "{e}");
                    Status::unavailable(e.to_string())
                }
            })?;
        tracing::info!(rpc = RPC, san = %service.san(), "platform certificate issued");
        Ok(Response::new(IssuePlatformCertificateResponse {
            certificate_pem: issued.pem(),
            trust_bundle_pem: self.ca.trust_bundle_pem(),
            not_after: chrono::DateTime::<chrono::Utc>::from(issued.not_after)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        }))
    }
}

/// The services the platform listener serves.
pub struct PlatformServices {
    /// None only where no run's events are received (a test of
    /// `PlatformIdentity` alone).
    pub execution_events: Option<ExecutionEventsService>,
    pub platform_identity: PlatformIdentityService,
    /// `POST /v1/seal/service-attest` (AEGIS ADR-167 D2): a platform
    /// service's certificate is the first proof for its SEAL service token.
    /// None only in a test of the other services alone.
    pub service_attest: Option<Arc<ServiceAttest>>,
}

/// Serve the platform services on `tcp`, over mutual TLS with the
/// orchestrator's platform certificate, which renews itself in place:
/// ExecutionEvents, PlatformIdentity and `POST /v1/seal/service-attest`.
pub async fn serve_platform(
    tcp: TcpListener,
    identity: Arc<ServerIdentity>,
    services: PlatformServices,
) -> anyhow::Result<()> {
    let config = identity
        .server_config()
        .map_err(|e| anyhow::anyhow!("the platform listener's TLS configuration: {e}"))?;
    let mut routes =
        tonic::service::Routes::new(PlatformIdentityServer::new(services.platform_identity));
    if let Some(execution_events) = services.execution_events {
        routes = routes.add_service(ExecutionEventsServer::new(execution_events));
    }
    let mut router = routes.into_axum_router();
    if let Some(service_attest) = services.service_attest {
        router = router.merge(service_attest.router());
    }
    tonic::transport::Server::builder()
        .add_routes(router.into())
        .serve_with_incoming(listener::incoming(tcp, config))
        .await
        .map_err(|e| anyhow::anyhow!("the platform listener stopped: {e}"))
}
