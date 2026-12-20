// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A first certificate in Kubernetes: TokenReview (ADR-171 Update U3)
//!
//! A platform service with no certificate yet presents its pod's
//! service-account token. The orchestrator asks the apiserver whose token it
//! is (`authentication.k8s.io/v1` `TokenReview`), authenticated as its own
//! service account, and maps the account to a SAN through
//! [`super::PlatformService::for_service_account`], a fixed table.

use std::path::PathBuf;

/// The orchestrator's own service-account files, as Kubernetes mounts them.
pub const SERVICE_ACCOUNT_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// A Kubernetes service account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceAccount {
    pub namespace: String,
    pub name: String,
}

impl std::fmt::Display for ServiceAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.namespace, self.name)
    }
}

/// Why a token could not be reviewed (not: why it was not authenticated).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the TokenReview could not be made: {0}")]
pub struct ReviewError(pub String);

/// Whose service-account token this is.
#[async_trait::async_trait]
pub trait ServiceAccountReviewer: Send + Sync {
    /// The service account the token authenticates, or none when it does
    /// not authenticate one.
    async fn review(&self, token: &str) -> Result<Option<ServiceAccount>, ReviewError>;

    /// The orchestrator's own namespace: the table maps accounts in it only.
    fn namespace(&self) -> &str;
}

/// TokenReview against the apiserver.
pub struct KubernetesTokenReview {
    api_url: String,
    own_token: PathBuf,
    namespace: String,
    client: reqwest::Client,
}

impl KubernetesTokenReview {
    /// `api_url` without a trailing slash; `own_token` is the file holding
    /// the orchestrator's service-account token, read on every review (a
    /// projected token rotates); `ca_pem` is the apiserver's CA.
    pub fn new(
        api_url: String,
        own_token: PathBuf,
        ca_pem: Option<Vec<u8>>,
        namespace: String,
    ) -> Result<Self, ReviewError> {
        let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10));
        if let Some(pem) = ca_pem {
            let certificate = reqwest::Certificate::from_pem(&pem)
                .map_err(|e| ReviewError(format!("the apiserver's CA: {e}")))?;
            builder = builder.add_root_certificate(certificate);
        }
        let client = builder.build().map_err(|e| ReviewError(e.to_string()))?;
        Ok(Self {
            api_url,
            own_token,
            namespace,
            client,
        })
    }

    /// The apiserver and service account of the pod the orchestrator runs
    /// in.
    pub fn in_cluster() -> Result<Self, ReviewError> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST").map_err(|_| {
            ReviewError(
                "KUBERNETES_SERVICE_HOST is not set: the orchestrator is not running in a pod"
                    .to_string(),
            )
        })?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".to_string());
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        let dir = PathBuf::from(SERVICE_ACCOUNT_DIR);
        let ca = std::fs::read(dir.join("ca.crt"))
            .map_err(|e| ReviewError(format!("{}: {e}", dir.join("ca.crt").display())))?;
        let namespace = std::fs::read_to_string(dir.join("namespace"))
            .map_err(|e| ReviewError(format!("{}: {e}", dir.join("namespace").display())))?;
        Self::new(
            format!("https://{host}:{port}"),
            dir.join("token"),
            Some(ca),
            namespace.trim().to_string(),
        )
    }
}

#[async_trait::async_trait]
impl ServiceAccountReviewer for KubernetesTokenReview {
    async fn review(&self, token: &str) -> Result<Option<ServiceAccount>, ReviewError> {
        let own = tokio::fs::read_to_string(&self.own_token)
            .await
            .map_err(|e| ReviewError(format!("{}: {e}", self.own_token.display())))?;
        let response = self
            .client
            .post(format!(
                "{}/apis/authentication.k8s.io/v1/tokenreviews",
                self.api_url
            ))
            .bearer_auth(own.trim())
            .json(&serde_json::json!({
                "apiVersion": "authentication.k8s.io/v1",
                "kind": "TokenReview",
                "spec": { "token": token },
            }))
            .send()
            .await
            .map_err(|e| ReviewError(e.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ReviewError(format!("the apiserver answered {status}")));
        }
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| ReviewError(format!("the apiserver's answer: {e}")))?;
        if body["status"]["authenticated"] != serde_json::Value::Bool(true) {
            return Ok(None);
        }
        let username = body["status"]["user"]["username"]
            .as_str()
            .unwrap_or_default();
        Ok(username
            .strip_prefix("system:serviceaccount:")
            .and_then(|account| account.split_once(':'))
            .map(|(namespace, name)| ServiceAccount {
                namespace: namespace.to_string(),
                name: name.to_string(),
            }))
    }

    fn namespace(&self) -> &str {
        &self.namespace
    }
}
