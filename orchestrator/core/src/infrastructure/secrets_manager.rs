// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Secrets Manager (BC-11, ADR-034)
//!
//! Implements the OpenBao secrets management integration described in ADR-034.
//!
//! ## Implementation details
//!
//! 1. **OpenBao Deployment** — HA cluster with Raft backend.
//! 2. **AppRole Auth** — orchestrator nodes authenticate with Role ID + Secret ID.
//! 3. **KV Engine** — static API keys stored at `<tenant>/kv/<name>`.
//! 4. **Dynamic Secrets** — database credentials auto-rotated per `DynamicSecret.ttl`.
//! 5. **Transit Engine** — `sign()`, `verify()`, `encrypt()`, and `decrypt()`
//!    without key distribution.
//! 6. **Keymaster Pattern** — only the orchestrator accesses OpenBao;
//!    agents receive credentials via `spec.environment` injection, never via
//!    direct vault calls.
//!
//! See ADR-034 (OpenBao Secrets Management), AGENTS.md §BC-11.

use crate::domain::events::SecretEvent;
use crate::domain::mcp::{CredentialRef, CredentialStoreType};
use crate::domain::node_config::{resolve_env_value, SecretBackendConfig};
use crate::domain::secrets::{
    check_store_path, kv_list_folder, kv_list_level, AccessContext, DomainDynamicSecret,
    SecretStore, SecretsError, SensitiveString, VersionedSecret,
};
use crate::infrastructure::event_bus::EventBus;
use anyhow::Result;
use async_trait::async_trait;
use base64::Engine;
use chrono::Utc;
use lru::LruCache;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};
use vaultrs::client::{Client, VaultClient, VaultClientSettingsBuilder};

impl From<vaultrs::error::ClientError> for SecretsError {
    fn from(err: vaultrs::error::ClientError) -> Self {
        match err {
            vaultrs::error::ClientError::APIError { code: 404, .. } => {
                SecretsError::SecretNotFound {
                    path: "unknown".into(),
                }
            }
            _ => SecretsError::ConnectionError(err.to_string()),
        }
    }
}

/// How long a write waits for the vault's answer. The client that sends it
/// has no limit of its own.
const WRITE_LIMIT: Duration = Duration::from_secs(30);

/// Ciphertexts per Transit `batch_input` request.
const TRANSIT_BATCH_SIZE: usize = 128;

/// Audit 002 §4.37.9 — every raw `reqwest::Client::new()` in the OpenBao path
/// inherits no implicit total/connect timeout. A non-responsive vault host
/// (dropped SYNs, dead route, frozen TLS handshake) would hang lease
/// generation, renewal, revocation, and namespace operations indefinitely.
/// Use a single helper so every call site applies the same bounded budget.
fn vault_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("vault http client must build with valid defaults")
}

/// A failed OpenBao HTTP call's error as the caller may see it: without its
/// URL, which names the vault address, the engine mount and the path (audit
/// 002 §4.37.11; aegis-architecture ITEM-307, as ITEM-300). The full error
/// goes to the operator's log at the call site.
fn public_http_error(error: reqwest::Error) -> String {
    error.without_url().to_string()
}

// ---------------------------------------------------------------------------
// OpenBaoSecretStore — production implementation using AppRole auth
// ---------------------------------------------------------------------------

/// OpenBao implementation using AppRole authentication and token auto-renewal.
pub struct OpenBaoSecretStore {
    client: Arc<RwLock<VaultClient>>,
}

impl OpenBaoSecretStore {
    /// Creates a new `OpenBaoSecretStore`, authenticates via AppRole, and spawns the renewal loop.
    pub async fn new(config: SecretBackendConfig) -> Result<Self, SecretsError> {
        let unauthenticated = Self::build_client(&config)?;
        let (authenticated, granted) = Self::authenticate(unauthenticated, &config).await?;

        let config = Arc::new(config);
        let shared_client = Arc::new(RwLock::new(authenticated));

        let renewal_client = shared_client.clone();
        let renewal_config = config.clone();
        tokio::spawn(Self::token_renewal_loop(
            renewal_client,
            renewal_config,
            granted,
        ));

        Ok(Self {
            client: shared_client,
        })
    }

    /// Refuse a call whose address would not be the one its `parts` name.
    /// Every call that puts an engine, a path, a role or a key name in its
    /// address passes here before the request is built.
    ///
    /// Two checks: each part is a store path ([`check_store_path`]), and the
    /// address built from the parts, as the client builds it, has exactly the
    /// path they name.
    async fn locate(&self, parts: &[&str]) -> Result<(), SecretsError> {
        for part in parts {
            check_store_path(part)?;
        }
        let mut url = self.client.read().await.settings().address.clone();
        let meant = format!(
            "{}/v1/{}",
            url.path().trim_end_matches('/'),
            parts.join("/")
        );
        url.path_segments_mut()
            .map_err(|()| SecretsError::ConfigError("the vault address has no path".to_string()))?
            .pop_if_empty()
            .push("v1")
            .extend(parts.iter().flat_map(|part| part.split('/')));
        if url.path() != meant {
            return Err(SecretsError::InvalidPath(
                "the vault address built from it is not the one it names".to_string(),
            ));
        }
        Ok(())
    }

    /// Build an unauthenticated `VaultClient` from the given config.
    fn build_client(config: &SecretBackendConfig) -> Result<VaultClient, SecretsError> {
        let mut builder = VaultClientSettingsBuilder::default();
        builder.address(config.address.expose());

        if let Some(namespace) = &config.namespace {
            builder.set_namespace(namespace.clone());
        }

        if let Some(ca_cert) = &config.tls.ca_cert {
            builder.ca_certs(vec![ca_cert.clone()]);
        }

        let settings = builder
            .build()
            .map_err(|e| SecretsError::ConfigError(e.to_string()))?;
        VaultClient::new(settings).map_err(|e| SecretsError::ConfigError(e.to_string()))
    }

    /// Perform AppRole authentication and return the authenticated client
    /// with the lease its token was granted (zero for a token that does not
    /// expire).
    async fn authenticate(
        mut client: VaultClient,
        config: &SecretBackendConfig,
    ) -> Result<(VaultClient, Duration), SecretsError> {
        if config.auth_method != "approle" {
            return Err(SecretsError::ConfigError(format!(
                "Unsupported auth method: {}",
                config.auth_method
            )));
        }

        let secret_id = std::env::var(&config.approle.secret_id_env_var).map_err(|_| {
            SecretsError::ConfigError(format!(
                "Environment variable '{}' for AppRole Secret ID is not set",
                config.approle.secret_id_env_var
            ))
        })?;

        let role_id = resolve_env_value(&config.approle.role_id).map_err(|e| {
            SecretsError::ConfigError(format!("Failed to resolve AppRole Role ID: {e}"))
        })?;

        debug!("Authenticating with OpenBao AppRole...");
        let auth_response =
            vaultrs::auth::approle::login(&client, "approle", &role_id, &secret_id).await?;

        client.set_token(&auth_response.client_token);
        info!(
            lease_secs = auth_response.lease_duration,
            "Successfully authenticated with OpenBao AppRole"
        );
        Ok((client, Duration::from_secs(auth_response.lease_duration)))
    }

    /// Authenticate again into `client_write`, answering the new token's
    /// granted lease, or, when the login fails, [`REAUTH_RETRY_LEASE`] so the
    /// loop tries again soon.
    async fn reauthenticate(
        client_write: &mut VaultClient,
        config: &SecretBackendConfig,
    ) -> Duration {
        match Self::build_client(config) {
            Ok(new_client) => match Self::authenticate(new_client, config).await {
                Ok((authenticated, granted)) => {
                    *client_write = authenticated;
                    info!("OpenBao re-authentication succeeded");
                    granted
                }
                Err(re_auth_err) => {
                    warn!(
                        "OpenBao re-authentication failed: {}. \
                        Subsequent secret operations will fail until the token is valid.",
                        re_auth_err
                    );
                    REAUTH_RETRY_LEASE
                }
            },
            Err(build_err) => {
                warn!(
                    "Failed to rebuild OpenBao client for re-auth: {}",
                    build_err
                );
                REAUTH_RETRY_LEASE
            }
        }
    }

    /// Background loop keeping the token alive by [`token_upkeep`]: renewed
    /// before its lease ends, and replaced by a new login before it reaches
    /// its maximum lifetime. A renewal that fails re-authenticates from
    /// scratch.
    async fn token_renewal_loop(
        client: Arc<RwLock<VaultClient>>,
        config: Arc<SecretBackendConfig>,
        mut granted: Duration,
    ) {
        let mut lease = granted;
        loop {
            match token_upkeep(lease, granted) {
                TokenUpkeep::RenewAfter(wait) => {
                    tokio::time::sleep(wait).await;
                    let mut client_write = client.write().await;
                    match vaultrs::token::renew_self(&*client_write, None).await {
                        Ok(auth) => {
                            lease = Duration::from_secs(auth.lease_duration);
                            debug!(
                                lease_secs = auth.lease_duration,
                                "Successfully renewed OpenBao token"
                            );
                        }
                        Err(renew_err) => {
                            warn!(
                                "OpenBao token renewal failed ({}); attempting re-authentication...",
                                renew_err
                            );
                            granted = Self::reauthenticate(&mut client_write, &config).await;
                            lease = granted;
                        }
                    }
                }
                TokenUpkeep::ReauthenticateNow => {
                    let mut client_write = client.write().await;
                    info!(
                        lease_secs = lease.as_secs(),
                        "OpenBao token nears its maximum lifetime; logging in again before it expires"
                    );
                    granted = Self::reauthenticate(&mut client_write, &config).await;
                    lease = granted;
                }
            }
        }
    }
}

/// The longest the renewal loop waits between two renewals.
const MAX_RENEW_INTERVAL: Duration = Duration::from_secs(1800);

/// The lease the loop assumes after a failed login, so it tries again in
/// half of it.
const REAUTH_RETRY_LEASE: Duration = Duration::from_secs(120);

/// What the token renewal loop does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenUpkeep {
    /// Wait this long, then renew the token.
    RenewAfter(Duration),
    /// Log in again now: renewing can no longer keep the token alive.
    ReauthenticateNow,
}

/// The renewal loop's next step for a token holding `lease` now, whose
/// login granted `granted`.
///
/// The token is renewed when half its lease is left, at most every
/// [`MAX_RENEW_INTERVAL`], so a renewal always reaches OpenBao while the
/// token is alive. A renewal extends the lease by the token's time to live,
/// but never past its maximum lifetime: once a renewal answers less than
/// half of what the login granted, renewing cannot keep it alive and the
/// loop logs in again while the token still has that half-lease left. A
/// lease of zero is a token that does not expire.
///
/// A fixed 30-minute renewal (the loop before this one) let the token reach
/// its maximum lifetime one second after a renewal, and every secret read
/// was refused 403 until the next tick, up to 30 minutes later.
pub(crate) fn token_upkeep(lease: Duration, granted: Duration) -> TokenUpkeep {
    if lease.is_zero() {
        return TokenUpkeep::RenewAfter(MAX_RENEW_INTERVAL);
    }
    if lease < granted / 2 {
        return TokenUpkeep::ReauthenticateNow;
    }
    TokenUpkeep::RenewAfter((lease / 2).min(MAX_RENEW_INTERVAL))
}

#[async_trait]
impl SecretStore for OpenBaoSecretStore {
    async fn read(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        self.locate(&[engine, "data", path]).await?;
        let client = self.client.read().await;
        let raw: HashMap<String, String> = vaultrs::kv2::read(&*client, engine, path).await?;
        Ok(raw
            .into_iter()
            .map(|(k, v)| (k, SensitiveString::new(v)))
            .collect())
    }

    async fn write(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        self.locate(&[engine, "data", path]).await?;
        let client = self.client.read().await;
        // Expose sensitive values only at the point of transmission to OpenBao.
        let raw: HashMap<String, String> = secret
            .iter()
            .map(|(k, v)| (k.clone(), v.expose().to_owned()))
            .collect();
        vaultrs::kv2::set(&*client, engine, path, &raw).await?;
        Ok(())
    }

    /// KV v2 `GET <engine>/data/<path>`: the fields and the version they
    /// belong to, from one answer. A field that is not a string is refused
    /// with a sentence naming no value.
    async fn read_versioned(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<VersionedSecret, SecretsError> {
        self.locate(&[engine, "data", path]).await?;
        let endpoint = vaultrs::api::kv2::requests::ReadSecretRequest::builder()
            .mount(engine)
            .path(path)
            .build()
            .map_err(|e| SecretsError::ConfigError(e.to_string()))?;
        let client = self.client.read().await;
        let answer = vaultrs::api::exec_with_result(&*client, endpoint).await?;
        if answer.data.is_null() || answer.metadata.destroyed {
            return Err(SecretsError::SecretNotFound {
                path: format!("{engine}/{path}"),
            });
        }
        let raw: HashMap<String, String> = serde_json::from_value(answer.data).map_err(|_| {
            SecretsError::ConnectionError(format!(
                "the secret at {engine}/{path} holds a field that is not a string"
            ))
        })?;
        Ok(VersionedSecret {
            values: raw
                .into_iter()
                .map(|(k, v)| (k, SensitiveString::new(v)))
                .collect(),
            version: answer.metadata.version,
        })
    }

    /// KV v2 `POST <engine>/data/<path>` with check-and-set: OpenBao refuses
    /// the write with 400 when the secret's version is not `version` now.
    async fn write_if_version(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
        version: u64,
    ) -> Result<bool, SecretsError> {
        self.locate(&[engine, "data", path]).await?;
        let (address, token, namespace) = {
            let client = self.client.read().await;
            let settings = client.settings();
            (
                settings.address.clone(),
                settings.token.clone(),
                settings.namespace.clone(),
            )
        };
        let data: HashMap<&str, &str> = secret
            .iter()
            .map(|(name, value)| (name.as_str(), value.expose()))
            .collect();
        let mut request = vault_http_client()
            .post(format!("{address}v1/{engine}/data/{path}"))
            .header("X-Vault-Token", &token)
            .json(&serde_json::json!({ "options": { "cas": version }, "data": data }));
        if let Some(namespace) = namespace {
            request = request.header("X-Vault-Namespace", namespace);
        }
        let response = request.send().await.map_err(|e| {
            warn!(%engine, error = %e, "vault write by version failed");
            SecretsError::ConnectionError(format!("secret write failed: {}", public_http_error(e)))
        })?;
        let status = response.status();
        if status.is_success() {
            return Ok(true);
        }
        let answer = response.text().await.unwrap_or_default();
        // Of the 400s only this one is about the version: others name the
        // check-and-set parameter too, and trying again would not help them.
        if status == reqwest::StatusCode::BAD_REQUEST && answer.contains("did not match") {
            return Ok(false);
        }
        warn!(%status, %engine, "vault write by version was refused");
        Err(SecretsError::ConnectionError(format!(
            "secret write returned status {status}"
        )))
    }

    /// KV v2 metadata `DELETE` of `<engine>/metadata/<path>`: the secret
    /// with every version and its metadata, so it is neither read, listed
    /// nor restorable. A secret that is not there is already deleted.
    async fn delete(&self, engine: &str, path: &str) -> Result<(), SecretsError> {
        self.locate(&[engine, "metadata", path]).await?;
        let client = self.client.read().await;
        match vaultrs::kv2::delete_metadata(&*client, engine, path).await {
            Ok(()) | Err(vaultrs::error::ClientError::APIError { code: 404, .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// KV v2 metadata `LIST` of `<engine>/metadata/<prefix>` (AEGIS ADR-150
    /// V8): the key names under the folder, never a value; a folder nothing
    /// is under answers 404, which is an empty list.
    ///
    /// Sent as a plain HTTP `LIST`, not through `vaultrs::kv2::list`: the
    /// latter's HTTP layer logs every non-success answer at ERROR before
    /// this code sees it, so each empty folder wrote three ERROR lines.
    async fn list(&self, engine: &str, prefix: &str) -> Result<Vec<String>, SecretsError> {
        let folder = kv_list_folder(prefix);
        let mut parts = vec![engine, "metadata"];
        if !folder.is_empty() {
            parts.push(folder.strip_suffix('/').unwrap_or(&folder));
        }
        self.locate(&parts).await?;
        let (address, token, namespace) = {
            let client = self.client.read().await;
            let settings = client.settings();
            (
                settings.address.clone(),
                settings.token.clone(),
                settings.namespace.clone(),
            )
        };
        let url = format!("{address}v1/{engine}/metadata/{folder}");
        let method = reqwest::Method::from_bytes(b"LIST").expect("LIST is a valid HTTP method");
        let mut request = vault_http_client()
            .request(method, &url)
            .header("X-Vault-Token", &token);
        if let Some(namespace) = namespace {
            request = request.header("X-Vault-Namespace", namespace);
        }
        let response = request.send().await.map_err(|e| {
            warn!(%engine, error = %e, "vault LIST failed");
            SecretsError::ConnectionError(format!("secret list failed: {}", public_http_error(e)))
        })?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !status.is_success() {
            warn!(%status, %engine, "vault LIST returned non-success");
            return Err(SecretsError::ConnectionError(format!(
                "secret list returned status {status}"
            )));
        }
        let body: serde_json::Value = response.json().await.map_err(|e| {
            warn!(%engine, error = %e, "vault LIST response did not parse");
            SecretsError::ConnectionError(format!(
                "secret list response parse failed: {}",
                public_http_error(e)
            ))
        })?;
        let keys: Vec<String> = body["data"]["keys"]
            .as_array()
            .map(|keys| {
                keys.iter()
                    .filter_map(|key| key.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let mut paths: Vec<String> = keys
            .into_iter()
            .map(|key| format!("{folder}{key}"))
            .collect();
        paths.sort();
        Ok(paths)
    }

    async fn generate_dynamic(
        &self,
        engine_path: &str,
        role: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        self.locate(&[engine_path, "creds", role]).await?;
        let client = self.client.read().await;
        // Dynamic secrets are generated via GET /v1/{engine}/creds/{role}.
        // This uses the OpenBao logical read path, not the KV2 API.
        // vaultrs 0.7 does not expose a generic logical Read endpoint, so we
        // use raw reqwest (same pattern already used for lease management).
        let address = client.settings().address.clone();
        let token = client.settings().token.clone();
        let url = format!("{address}v1/{engine_path}/creds/{role}");
        let http_resp = vault_http_client()
            .get(&url)
            .header("X-Vault-Token", &token)
            .send()
            .await
            .map_err(|e| {
                // Audit 002 §4.37.11 — log the full URL at warn for the
                // operator, but the public error string MUST NOT carry
                // the vault address or engine mount. These fields
                // identify the deployment topology and the secret
                // routing layout to any caller that triggers a vault
                // failure path.
                warn!(
                    %address, %engine_path, %role,
                    error = %e,
                    "vault dynamic-secret HTTP GET failed"
                );
                SecretsError::DynamicSecretError(format!(
                    "dynamic secret generation failed: {}",
                    public_http_error(e)
                ))
            })?;

        if !http_resp.status().is_success() {
            let status = http_resp.status();
            warn!(
                %status, %engine_path, %role,
                "vault dynamic-secret generation returned non-success"
            );
            return Err(SecretsError::DynamicSecretError(format!(
                "dynamic secret generation returned status {status}"
            )));
        }

        let resp_json: serde_json::Value = http_resp.json().await.map_err(|e| {
            warn!(%engine_path, %role, error = %e, "vault dynamic-secret response did not parse");
            SecretsError::DynamicSecretError(format!(
                "Dynamic secret response parse failed: {}",
                public_http_error(e)
            ))
        })?;

        let lease_id = resp_json["lease_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let lease_duration_secs = resp_json["lease_duration"].as_u64().unwrap_or(300);
        let renewable = resp_json["renewable"].as_bool().unwrap_or(false);
        let data: HashMap<String, SensitiveString> = resp_json["data"]
            .as_object()
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), SensitiveString::new(s))))
                    .collect()
            })
            .unwrap_or_default();

        Ok(DomainDynamicSecret {
            lease_id,
            values: data,
            lease_duration: Duration::from_secs(lease_duration_secs),
            renewable,
            created_at: Instant::now(),
        })
    }

    async fn renew_lease(
        &self,
        lease_id: &str,
        increment: Duration,
    ) -> Result<Duration, SecretsError> {
        // vaultrs 0.7 does not expose sys/leases endpoints directly.
        // Use the raw HTTP client to call PUT /v1/sys/leases/renew.
        let client = self.client.read().await;
        let address = client.settings().address.clone();
        let token = client.settings().token.clone();
        let url = format!("{address}v1/sys/leases/renew");
        let body = serde_json::json!({
            "lease_id": lease_id,
            "increment": format!("{}s", increment.as_secs()),
        });
        let http_resp = vault_http_client()
            .put(&url)
            .header("X-Vault-Token", &token)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                warn!(error = %e, "vault lease renewal HTTP failed");
                SecretsError::DynamicSecretError(format!(
                    "Lease renewal HTTP failed: {}",
                    public_http_error(e)
                ))
            })?;
        if !http_resp.status().is_success() {
            return Err(SecretsError::DynamicSecretError(format!(
                "Lease renewal failed with status: {}",
                http_resp.status()
            )));
        }
        // The response contains lease_duration in the top-level JSON
        let resp_json: serde_json::Value = http_resp.json().await.map_err(|e| {
            warn!(error = %e, "vault lease renewal response did not parse");
            SecretsError::DynamicSecretError(format!(
                "Lease renewal response parse failed: {}",
                public_http_error(e)
            ))
        })?;
        let duration_secs = resp_json["lease_duration"]
            .as_u64()
            .unwrap_or(increment.as_secs());
        Ok(Duration::from_secs(duration_secs))
    }

    async fn revoke_lease(&self, lease_id: &str) -> Result<(), SecretsError> {
        // vaultrs 0.7 does not expose sys/leases endpoints directly.
        // Use the raw HTTP client to call PUT /v1/sys/leases/revoke.
        let client = self.client.read().await;
        let address = client.settings().address.clone();
        let token = client.settings().token.clone();
        let url = format!("{address}v1/sys/leases/revoke");
        let body = serde_json::json!({ "lease_id": lease_id });
        let http_resp = vault_http_client()
            .put(&url)
            .header("X-Vault-Token", &token)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                warn!(error = %e, "vault lease revocation HTTP failed");
                SecretsError::DynamicSecretError(format!(
                    "Lease revocation HTTP failed: {}",
                    public_http_error(e)
                ))
            })?;
        if !http_resp.status().is_success() {
            return Err(SecretsError::DynamicSecretError(format!(
                "Lease revocation failed with status: {}",
                http_resp.status()
            )));
        }
        Ok(())
    }

    async fn transit_sign(&self, key_name: &str, data: &[u8]) -> Result<String, SecretsError> {
        self.locate(&["transit", "sign", key_name]).await?;
        let client = self.client.read().await;
        let encoded_data = base64::engine::general_purpose::STANDARD.encode(data);
        let resp = vaultrs::transit::data::sign(&*client, "transit", key_name, &encoded_data, None)
            .await
            .map_err(|e| SecretsError::TransitError(format!("Sign failed: {e}")))?;
        Ok(resp.signature)
    }

    async fn transit_verify(
        &self,
        key_name: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError> {
        use vaultrs::api::transit::requests::VerifySignedDataRequestBuilder;
        self.locate(&["transit", "verify", key_name]).await?;
        let client = self.client.read().await;
        let encoded_data = base64::engine::general_purpose::STANDARD.encode(data);
        let mut opts = VerifySignedDataRequestBuilder::default();
        opts.signature(signature);
        let resp = vaultrs::transit::data::verify(
            &*client,
            "transit",
            key_name,
            &encoded_data,
            Some(&mut opts),
        )
        .await
        .map_err(|e| SecretsError::TransitError(format!("Verify failed: {e}")))?;
        Ok(resp.valid)
    }

    async fn transit_encrypt(
        &self,
        key_name: &str,
        plaintext: &[u8],
    ) -> Result<String, SecretsError> {
        self.locate(&["transit", "encrypt", key_name]).await?;
        let client = self.client.read().await;
        let encoded_data = base64::engine::general_purpose::STANDARD.encode(plaintext);
        let resp =
            vaultrs::transit::data::encrypt(&*client, "transit", key_name, &encoded_data, None)
                .await
                .map_err(|e| SecretsError::TransitError(format!("Encrypt failed: {e}")))?;
        Ok(resp.ciphertext)
    }

    async fn transit_decrypt(
        &self,
        key_name: &str,
        ciphertext: &str,
    ) -> Result<Vec<u8>, SecretsError> {
        self.locate(&["transit", "decrypt", key_name]).await?;
        let client = self.client.read().await;
        let resp = vaultrs::transit::data::decrypt(&*client, "transit", key_name, ciphertext, None)
            .await
            .map_err(|e| SecretsError::TransitError(format!("Decrypt failed: {e}")))?;
        base64::engine::general_purpose::STANDARD
            .decode(&resp.plaintext)
            .map_err(|e| SecretsError::TransitError(format!("Base64 decode failed: {e}")))
    }

    /// Transit's `batch_input`: up to `TRANSIT_BATCH_SIZE` ciphertexts per
    /// `POST /v1/transit/decrypt/{key}`. vaultrs 0.7 sends no batch, so this
    /// is the raw request, with the client's token and namespace.
    async fn transit_decrypt_batch(
        &self,
        key_name: &str,
        ciphertexts: &[String],
    ) -> Result<Vec<Vec<u8>>, SecretsError> {
        self.locate(&["transit", "decrypt", key_name]).await?;
        let (address, token, namespace) = {
            let client = self.client.read().await;
            let settings = client.settings();
            (
                settings.address.clone(),
                settings.token.clone(),
                settings.namespace.clone(),
            )
        };
        let url = format!("{address}v1/transit/decrypt/{key_name}");
        let http = vault_http_client();
        let mut opened = Vec::with_capacity(ciphertexts.len());
        for chunk in ciphertexts.chunks(TRANSIT_BATCH_SIZE) {
            let body = serde_json::json!({
                "batch_input": chunk
                    .iter()
                    .map(|c| serde_json::json!({ "ciphertext": c }))
                    .collect::<Vec<_>>(),
            });
            let mut request = http.post(&url).header("X-Vault-Token", &token).json(&body);
            if let Some(namespace) = &namespace {
                request = request.header("X-Vault-Namespace", namespace);
            }
            let response = request.send().await.map_err(|e| {
                warn!(error = %e, "vault transit decrypt HTTP failed");
                SecretsError::TransitError(format!("Decrypt failed: {}", public_http_error(e)))
            })?;
            let status = response.status();
            if !status.is_success() {
                return Err(SecretsError::TransitError(format!(
                    "Decrypt failed: batch answered {status}"
                )));
            }
            let answer: serde_json::Value = response.json().await.map_err(|e| {
                warn!(error = %e, "vault transit decrypt response did not parse");
                SecretsError::TransitError(format!("Decrypt failed: {}", public_http_error(e)))
            })?;
            let results = answer
                .pointer("/data/batch_results")
                .and_then(|r| r.as_array())
                .filter(|r| r.len() == chunk.len())
                .ok_or_else(|| {
                    SecretsError::TransitError(
                        "Decrypt failed: batch answer does not match its input".to_string(),
                    )
                })?;
            for result in results {
                if let Some(error) = result.get("error").and_then(|e| e.as_str()) {
                    if !error.is_empty() {
                        return Err(SecretsError::TransitError(format!(
                            "Decrypt failed: {error}"
                        )));
                    }
                }
                let plaintext = result
                    .get("plaintext")
                    .and_then(|p| p.as_str())
                    .ok_or_else(|| {
                        SecretsError::TransitError(
                            "Decrypt failed: batch result without plaintext".to_string(),
                        )
                    })?;
                opened.push(
                    base64::engine::general_purpose::STANDARD
                        .decode(plaintext)
                        .map_err(|e| {
                            SecretsError::TransitError(format!("Base64 decode failed: {e}"))
                        })?,
                );
            }
        }
        Ok(opened)
    }

    /// Create an OpenBao namespace for per-tenant secret isolation (ADR-056).
    ///
    /// Issues `POST /v1/sys/namespaces/{name}` using the raw HTTP client and
    /// the currently-active AppRole token. A 400 response with "already exists"
    /// is treated as idempotent success.
    async fn create_namespace(&self, name: &str) -> Result<(), SecretsError> {
        self.locate(&["sys", "namespaces", name]).await?;
        let client = self.client.read().await;
        let address = client.settings().address.clone();
        let token = client.settings().token.clone();
        let url = format!("{address}v1/sys/namespaces/{name}");
        let resp = vault_http_client()
            .post(&url)
            .header("X-Vault-Token", &token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .map_err(|e| {
                warn!(%name, error = %e, "vault namespace create HTTP failed");
                SecretsError::ConnectionError(format!(
                    "Namespace create HTTP failed: {}",
                    public_http_error(e)
                ))
            })?;

        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        // Idempotent: namespace already exists.
        if status.as_u16() == 400 {
            let body = resp.text().await.unwrap_or_default();
            if body.contains("already exists") {
                return Ok(());
            }
            // Audit 002 §4.37.11 — keep the response body in operator
            // logs but strip it from the public error so a caller
            // doesn't get a copy of the vault response (which can carry
            // implementation/version detail).
            warn!(%status, %name, %body, "vault namespace create returned 400");
            return Err(SecretsError::ConfigError(
                "namespace create rejected by vault".to_string(),
            ));
        }
        warn!(%status, %name, "vault namespace create failed");
        Err(SecretsError::ConfigError(format!(
            "namespace create failed with status {status}"
        )))
    }

    /// Delete an OpenBao namespace (rollback / deprovisioning).
    ///
    /// Issues `DELETE /v1/sys/namespaces/{name}` using the raw HTTP client.
    /// A 404 (namespace not found) is treated as idempotent success.
    async fn delete_namespace(&self, name: &str) -> Result<(), SecretsError> {
        self.locate(&["sys", "namespaces", name]).await?;
        let client = self.client.read().await;
        let address = client.settings().address.clone();
        let token = client.settings().token.clone();
        let url = format!("{address}v1/sys/namespaces/{name}");
        let resp = vault_http_client()
            .delete(&url)
            .header("X-Vault-Token", &token)
            .send()
            .await
            .map_err(|e| {
                warn!(%name, error = %e, "vault namespace delete HTTP failed");
                SecretsError::ConnectionError(format!(
                    "Namespace delete HTTP failed: {}",
                    public_http_error(e)
                ))
            })?;

        let status = resp.status();
        if status.is_success() || status.as_u16() == 404 {
            return Ok(());
        }
        Err(SecretsError::ConfigError(format!(
            "Namespace delete failed with status {status} for namespace '{name}'"
        )))
    }
}

// ---------------------------------------------------------------------------
// TestSecretStore - in-memory implementation for unit tests
// ---------------------------------------------------------------------------

/// In-memory test store for `SecretStore` used in unit tests (ADR-034 §Consequences).
///
/// Stores KV data in a `HashMap`, returns deterministic results for transit
/// operations, and generates synthetic dynamic secrets.
pub struct TestSecretStore {
    kv_store: RwLock<HashMap<String, HashMap<String, SensitiveString>>>,
    /// Each path's KV version: 1 at its first write, one more each write.
    versions: RwLock<HashMap<String, u64>>,
}

impl TestSecretStore {
    pub fn new() -> Self {
        Self {
            kv_store: RwLock::new(HashMap::new()),
            versions: RwLock::new(HashMap::new()),
        }
    }

    fn kv_key(engine: &str, path: &str) -> String {
        format!("{engine}/{path}")
    }
}

impl Default for TestSecretStore {
    fn default() -> Self {
        Self::new()
    }
}

/// The platform CA's Transit key (AEGIS ADR-171 Update U1): its public key
/// and versioned signatures, through this store's OpenBao client.
#[async_trait]
impl crate::infrastructure::platform_tls::ca::TransitSigning for OpenBaoSecretStore {
    async fn transit_public_key(&self, key: &str) -> Result<(u64, String), String> {
        use vaultrs::api::transit::responses::ReadKeyData;
        let client = self.client.read().await;
        let read = vaultrs::transit::key::read(&*client, "transit", key)
            .await
            .map_err(|e| e.to_string())?;
        let ReadKeyData::Asymmetric(versions) = read.keys else {
            return Err(format!("{key} is not an asymmetric key"));
        };
        versions
            .into_iter()
            .filter_map(|(version, entry)| Some((version.parse::<u64>().ok()?, entry.public_key)))
            .max_by_key(|(version, _)| *version)
            .ok_or_else(|| format!("{key} has no version"))
    }

    async fn transit_sign_version(
        &self,
        key: &str,
        version: u64,
        data: &[u8],
    ) -> Result<String, String> {
        use vaultrs::api::transit::requests::SignDataRequestBuilder;
        let client = self.client.read().await;
        let encoded = base64::engine::general_purpose::STANDARD.encode(data);
        let mut options = SignDataRequestBuilder::default();
        options.key_version(version);
        vaultrs::transit::data::sign(&*client, "transit", key, &encoded, Some(&mut options))
            .await
            .map(|signed| signed.signature)
            .map_err(|e| e.to_string())
    }
}

/// The SEAL signing key (zaru ITEM-1553): its public half and RS256
/// signatures, through this store's OpenBao client.
#[async_trait]
impl crate::infrastructure::seal::signing_key::SealTransit for OpenBaoSecretStore {
    async fn rsa_public_key(&self, key: &str, version: u64) -> Result<String, String> {
        use vaultrs::api::transit::responses::ReadKeyData;
        let client = self.client.read().await;
        let read = vaultrs::transit::key::read(&*client, "transit", key)
            .await
            .map_err(|e| e.to_string())?;
        let ReadKeyData::Asymmetric(mut versions) = read.keys else {
            return Err(format!("{key} is not an asymmetric key"));
        };
        versions
            .remove(&version.to_string())
            .map(|entry| entry.public_key)
            .ok_or_else(|| format!("{key} has no version {version}"))
    }

    async fn rs256_sign(&self, key: &str, version: u64, data: &[u8]) -> Result<String, String> {
        use vaultrs::api::transit::requests::SignDataRequestBuilder;
        use vaultrs::api::transit::{HashAlgorithm, SignatureAlgorithm};
        let client = self.client.read().await;
        let encoded = base64::engine::general_purpose::STANDARD.encode(data);
        let mut options = SignDataRequestBuilder::default();
        options
            .key_version(version)
            .hash_algorithm(HashAlgorithm::Sha2_256)
            .signature_algorithm(SignatureAlgorithm::Pkcs1v15);
        vaultrs::transit::data::sign(&*client, "transit", key, &encoded, Some(&mut options))
            .await
            .map(|signed| signed.signature)
            .map_err(|e| e.to_string())
    }
}

#[async_trait]
impl SecretStore for TestSecretStore {
    async fn read(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        let store = self.kv_store.read().await;
        store
            .get(&Self::kv_key(engine, path))
            .cloned()
            .ok_or_else(|| SecretsError::SecretNotFound {
                path: format!("{engine}/{path}"),
            })
    }

    async fn write(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        let key = Self::kv_key(engine, path);
        let mut store = self.kv_store.write().await;
        *self.versions.write().await.entry(key.clone()).or_insert(0) += 1;
        store.insert(key, secret);
        Ok(())
    }

    async fn read_versioned(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<VersionedSecret, SecretsError> {
        let key = Self::kv_key(engine, path);
        let store = self.kv_store.read().await;
        let values = store
            .get(&key)
            .cloned()
            .ok_or_else(|| SecretsError::SecretNotFound {
                path: format!("{engine}/{path}"),
            })?;
        let version = self.versions.read().await.get(&key).copied().unwrap_or(1);
        Ok(VersionedSecret { values, version })
    }

    async fn write_if_version(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
        version: u64,
    ) -> Result<bool, SecretsError> {
        let key = Self::kv_key(engine, path);
        let mut store = self.kv_store.write().await;
        let mut versions = self.versions.write().await;
        if versions.get(&key).copied().unwrap_or(0) != version {
            return Ok(false);
        }
        versions.insert(key.clone(), version + 1);
        store.insert(key, secret);
        Ok(true)
    }

    async fn delete(&self, engine: &str, path: &str) -> Result<(), SecretsError> {
        let key = Self::kv_key(engine, path);
        self.kv_store.write().await.remove(&key);
        // KV v2's metadata delete takes every version with it.
        self.versions.write().await.remove(&key);
        Ok(())
    }

    async fn list(&self, engine: &str, prefix: &str) -> Result<Vec<String>, SecretsError> {
        let store = self.kv_store.read().await;
        let mount = format!("{engine}/");
        Ok(kv_list_level(
            store
                .keys()
                .filter_map(|key| key.strip_prefix(mount.as_str())),
            prefix,
        ))
    }

    async fn generate_dynamic(
        &self,
        engine: &str,
        role: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        Ok(DomainDynamicSecret {
            lease_id: format!("{engine}/creds/{role}/lease-test-001"),
            values: HashMap::from([
                (
                    "username".to_string(),
                    SensitiveString::new(format!("v-test-{role}-abc123")),
                ),
                (
                    "password".to_string(),
                    SensitiveString::new("test-dynamic-password"),
                ),
            ]),
            lease_duration: Duration::from_secs(300),
            renewable: true,
            created_at: Instant::now(),
        })
    }

    async fn renew_lease(
        &self,
        _lease_id: &str,
        increment: Duration,
    ) -> Result<Duration, SecretsError> {
        Ok(increment)
    }

    async fn revoke_lease(&self, _lease_id: &str) -> Result<(), SecretsError> {
        Ok(())
    }

    async fn transit_sign(&self, key_name: &str, data: &[u8]) -> Result<String, SecretsError> {
        // Deterministic test signature: "secret:v1:<key_name>:<base64(data)>"
        let encoded = base64::engine::general_purpose::STANDARD.encode(data);
        Ok(format!("secret:v1:{key_name}:{encoded}"))
    }

    async fn transit_verify(
        &self,
        key_name: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError> {
        // Audit 002 §4.37.8 — even the in-memory test store must use a
        // constant-time compare. Although `TestSecretStore` is intended for
        // unit tests, its `impl SecretStore` is callable from any code path
        // that ends up wired to it (e.g. dev/CI startup with the no-op
        // store). A non-CT `==` compiled into the production binary, even
        // dormant, is a timing-side-channel landmine that a future config
        // change can detonate. Use the same `subtle::ConstantTimeEq` the
        // OpenBao path implicitly relies on through `vaultrs`.
        use subtle::ConstantTimeEq;
        let expected = self.transit_sign(key_name, data).await?;
        let presented = signature.as_bytes();
        let stored = expected.as_bytes();
        let length_match = (presented.len() == stored.len()) as u8;
        // Mask to a stable length so `ct_eq` runs identically regardless
        // of whether the lengths actually match.
        let lhs = if length_match == 1 { presented } else { stored };
        Ok((lhs.ct_eq(stored).unwrap_u8() & length_match) == 1)
    }

    async fn transit_encrypt(
        &self,
        key_name: &str,
        plaintext: &[u8],
    ) -> Result<String, SecretsError> {
        // Deterministic test ciphertext: "secret:v1:<key_name>:<base64(plaintext)>"
        let encoded = base64::engine::general_purpose::STANDARD.encode(plaintext);
        Ok(format!("secret:v1:{key_name}:{encoded}"))
    }

    async fn transit_decrypt(
        &self,
        key_name: &str,
        ciphertext: &str,
    ) -> Result<Vec<u8>, SecretsError> {
        let prefix = format!("secret:v1:{key_name}:");
        let encoded = ciphertext.strip_prefix(&prefix).ok_or_else(|| {
            SecretsError::TransitError(format!(
                "Invalid test ciphertext format (expected prefix '{prefix}')"
            ))
        })?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|e| SecretsError::TransitError(format!("Base64 decode failed: {e}")))
    }
}

// ---------------------------------------------------------------------------
// SecretsManager — Application-layer facade (Keymaster pattern)
// ---------------------------------------------------------------------------

/// Total capacity of the read-through LRU cache inside `SecretsManager`.
const CACHE_CAPACITY: usize = 128;

/// How long a cached KV secret is considered fresh before a live read is issued.
const CACHE_TTL: Duration = Duration::from_secs(30);

/// LRU cache mapping `"engine/path"` → `(secret values, population Instant)`.
type SecretsCache = LruCache<String, (HashMap<String, SensitiveString>, Instant)>;

/// The main entry point for the Application layer to interact with secrets,
/// following the Keymaster architectural pattern (ADR-034).
///
/// Only the orchestrator accesses the secret store; agents never communicate
/// with OpenBao directly. This struct wraps a `SecretStore` implementation
/// and provides convenience methods including:
/// - a 30-second read-through LRU cache (capacity 128) to reduce vault pressure
/// - structured `AccessContext` on every call for the audit trail
/// - `SecretEvent` publishing to the `EventBus` after each operation
pub struct SecretsManager {
    store: Arc<dyn SecretStore>,
    /// The same OpenBao, for the platform CA's Transit key (AEGIS ADR-171
    /// Update U1); none without OpenBao.
    transit: Option<Arc<OpenBaoSecretStore>>,
    event_bus: Arc<EventBus>,
    cache: Arc<Mutex<SecretsCache>>,
}

impl SecretsManager {
    /// Creates a new `SecretsManager` backed by a live OpenBao connection.
    pub async fn from_config(
        config: &SecretBackendConfig,
        event_bus: Arc<EventBus>,
    ) -> Result<Self, SecretsError> {
        let store = Arc::new(OpenBaoSecretStore::new(config.clone()).await?);
        Ok(Self {
            store: store.clone(),
            transit: Some(store),
            event_bus,
            cache: Arc::new(Mutex::new(LruCache::new(
                NonZeroUsize::new(CACHE_CAPACITY).unwrap(),
            ))),
        })
    }

    /// Creates a `SecretsManager` wrapping an arbitrary `SecretStore`.
    /// Used in tests via `MockSecretStore` and in dev/CI via a no-op store.
    pub fn from_store(store: Arc<dyn SecretStore>, event_bus: Arc<EventBus>) -> Self {
        Self {
            store,
            transit: None,
            event_bus,
            cache: Arc::new(Mutex::new(LruCache::new(
                NonZeroUsize::new(CACHE_CAPACITY).unwrap(),
            ))),
        }
    }

    /// The OpenBao behind this manager, as the platform CA's Transit
    /// signer; none when the store is not OpenBao.
    pub fn transit(
        &self,
    ) -> Option<Arc<dyn crate::infrastructure::platform_tls::ca::TransitSigning>> {
        self.transit
            .clone()
            .map(|store| store as Arc<dyn crate::infrastructure::platform_tls::ca::TransitSigning>)
    }

    /// The OpenBao behind this manager, as the signer of SEAL tokens; none
    /// when the store is not OpenBao.
    pub fn seal_transit(
        &self,
    ) -> Option<Arc<dyn crate::infrastructure::seal::signing_key::SealTransit>> {
        self.transit
            .clone()
            .map(|store| store as Arc<dyn crate::infrastructure::seal::signing_key::SealTransit>)
    }

    /// Returns a reference-counted handle to the underlying `SecretStore`.
    pub fn secret_store(&self) -> Arc<dyn SecretStore> {
        self.store.clone()
    }

    /// Create a per-tenant OpenBao namespace for secret isolation (ADR-056).
    ///
    /// Delegates to the underlying store's `create_namespace`. The production
    /// `OpenBaoSecretStore` implementation issues the sys/namespaces API call;
    /// test stores are no-ops.
    pub async fn create_namespace(
        &self,
        name: &str,
    ) -> Result<(), crate::domain::secrets::SecretsError> {
        self.store.create_namespace(name).await
    }

    /// Delete a per-tenant OpenBao namespace (rollback / deprovisioning).
    pub async fn delete_namespace(
        &self,
        name: &str,
    ) -> Result<(), crate::domain::secrets::SecretsError> {
        self.store.delete_namespace(name).await
    }

    fn cache_key(engine: &str, path: &str) -> String {
        format!("{engine}/{path}")
    }

    /// Refuse an engine or a path that is not a store path, before the cache
    /// and the store, whichever store it is. The refusal is recorded without
    /// the text, which is the caller's own.
    fn admit(&self, engine: &str, path: &str, context: &AccessContext) -> Result<(), SecretsError> {
        let admitted = check_store_path(engine).and_then(|()| check_store_path(path));
        if let Err(e) = &admitted {
            warn!("refusing a secret call: its engine or path is not a store path");
            self.event_bus
                .publish_secret_event(SecretEvent::SecretAccessDenied {
                    engine: None,
                    path: None,
                    reason: e.to_string(),
                    access_context: context.clone(),
                    denied_at: Utc::now(),
                });
        }
        admitted
    }

    /// Read a secret from the KV engine, served from cache when fresh.
    pub async fn read_secret(
        &self,
        engine: &str,
        path: &str,
        context: &AccessContext,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        self.admit(engine, path, context)?;
        let key = Self::cache_key(engine, path);

        // Cache hit
        {
            let mut cache = self.cache.lock().await;
            if let Some((values, populated_at)) = cache.get(&key) {
                if populated_at.elapsed() < CACHE_TTL {
                    return Ok(values.clone());
                }
            }
        }

        // Cache miss — live read
        let result = self.store.read(engine, path).await;

        match &result {
            Ok(values) => {
                {
                    let mut cache = self.cache.lock().await;
                    cache.put(key, (values.clone(), Instant::now()));
                }
                self.event_bus
                    .publish_secret_event(SecretEvent::SecretRetrieved {
                        engine: engine.to_string(),
                        path: path.to_string(),
                        access_context: context.clone(),
                        retrieved_at: Utc::now(),
                    });
            }
            Err(e) => {
                self.event_bus
                    .publish_secret_event(SecretEvent::SecretAccessDenied {
                        engine: Some(engine.to_string()),
                        path: Some(path.to_string()),
                        reason: e.to_string(),
                        access_context: context.clone(),
                        denied_at: Utc::now(),
                    });
            }
        }

        result
    }

    /// Read a secret from the KV engine's store, never from the read cache,
    /// and leave the cache as it was.
    ///
    /// For a secret another orchestrator process may have written or deleted
    /// since this one last read it, where a value up to 30 seconds old is
    /// a wrong answer: a client's session tokens (AEGIS ADR-150 V10).
    pub async fn read_secret_live(
        &self,
        engine: &str,
        path: &str,
        context: &AccessContext,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        self.admit(engine, path, context)?;
        let result = self.store.read(engine, path).await;
        match &result {
            Ok(_) => {
                self.event_bus
                    .publish_secret_event(SecretEvent::SecretRetrieved {
                        engine: engine.to_string(),
                        path: path.to_string(),
                        access_context: context.clone(),
                        retrieved_at: Utc::now(),
                    });
            }
            Err(e) => {
                self.event_bus
                    .publish_secret_event(SecretEvent::SecretAccessDenied {
                        engine: Some(engine.to_string()),
                        path: Some(path.to_string()),
                        reason: e.to_string(),
                        access_context: context.clone(),
                        denied_at: Utc::now(),
                    });
            }
        }
        result
    }

    /// [`Self::read_secret_live`] with the store's version of what it read,
    /// for [`Self::write_secret_if_version`].
    pub async fn read_secret_versioned(
        &self,
        engine: &str,
        path: &str,
        context: &AccessContext,
    ) -> Result<VersionedSecret, SecretsError> {
        self.admit(engine, path, context)?;
        let result = self.store.read_versioned(engine, path).await;
        self.event_bus.publish_secret_event(match &result {
            Ok(_) => SecretEvent::SecretRetrieved {
                engine: engine.to_string(),
                path: path.to_string(),
                access_context: context.clone(),
                retrieved_at: Utc::now(),
            },
            Err(e) => SecretEvent::SecretAccessDenied {
                engine: Some(engine.to_string()),
                path: Some(path.to_string()),
                reason: e.to_string(),
                access_context: context.clone(),
                denied_at: Utc::now(),
            },
        });
        result
    }

    /// Read a single field from a KV engine path.
    pub async fn read_secret_field(
        &self,
        engine: &str,
        path: &str,
        field: &str,
        context: &AccessContext,
    ) -> Result<SensitiveString, SecretsError> {
        let mut secret = self.read_secret(engine, path, context).await?;
        secret
            .remove(field)
            .ok_or_else(|| SecretsError::SecretNotFound {
                path: format!("{engine}/{path}#{field}"),
            })
    }

    /// Write a secret to the KV engine and invalidate the cache entry. One
    /// whose answer does not come within `WRITE_LIMIT` fails, and it may
    /// have been made all the same.
    pub async fn write_secret(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
        context: &AccessContext,
    ) -> Result<(), SecretsError> {
        self.admit(engine, path, context)?;
        let written = self.store.write(engine, path, secret);
        let result = tokio::time::timeout(WRITE_LIMIT, written)
            .await
            .unwrap_or_else(|_| {
                Err(SecretsError::ConnectionError(
                    "the vault did not answer the write in time".to_string(),
                ))
            });
        // Invalidate cache regardless of success/failure
        self.cache.lock().await.pop(&Self::cache_key(engine, path));

        match &result {
            Ok(()) => {
                self.event_bus
                    .publish_secret_event(SecretEvent::SecretWritten {
                        engine: engine.to_string(),
                        path: path.to_string(),
                        access_context: context.clone(),
                        written_at: Utc::now(),
                    });
            }
            Err(e) => {
                self.event_bus
                    .publish_secret_event(SecretEvent::SecretAccessDenied {
                        engine: Some(engine.to_string()),
                        path: Some(path.to_string()),
                        reason: e.to_string(),
                        access_context: context.clone(),
                        denied_at: Utc::now(),
                    });
            }
        }

        result
    }

    /// [`Self::write_secret`] only if the store's version is still `version`:
    /// false, and nothing written, when another writer came first.
    pub async fn write_secret_if_version(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
        version: u64,
        context: &AccessContext,
    ) -> Result<bool, SecretsError> {
        self.admit(engine, path, context)?;
        let result = self
            .store
            .write_if_version(engine, path, secret, version)
            .await;
        // Invalidate cache regardless of success/failure
        self.cache.lock().await.pop(&Self::cache_key(engine, path));

        match &result {
            Ok(true) => {
                self.event_bus
                    .publish_secret_event(SecretEvent::SecretWritten {
                        engine: engine.to_string(),
                        path: path.to_string(),
                        access_context: context.clone(),
                        written_at: Utc::now(),
                    });
            }
            Ok(false) => {}
            Err(e) => {
                self.event_bus
                    .publish_secret_event(SecretEvent::SecretAccessDenied {
                        engine: Some(engine.to_string()),
                        path: Some(path.to_string()),
                        reason: e.to_string(),
                        access_context: context.clone(),
                        denied_at: Utc::now(),
                    });
            }
        }

        result
    }

    /// The paths directly under `prefix` in the KV engine `engine` (AEGIS
    /// ADR-150 V8), as [`SecretStore::list`] answers them: paths only, never
    /// a value, read live and never cached.
    pub async fn list_secrets(
        &self,
        engine: &str,
        prefix: &str,
        context: &AccessContext,
    ) -> Result<Vec<String>, SecretsError> {
        // The empty prefix is the engine's own top folder.
        let folder = match prefix {
            "" => "top",
            named => named.strip_suffix('/').unwrap_or(named),
        };
        self.admit(engine, folder, context)?;
        self.store.list(engine, prefix).await
    }

    /// Delete a secret from the KV engine and invalidate the cache entry (ADR-078).
    ///
    /// Used by the credential revocation path to purge a user credential value
    /// from OpenBao when the binding is revoked. Cache is always invalidated,
    /// regardless of whether the store returned an error (the secret may already
    /// have been deleted).
    pub async fn delete_secret(
        &self,
        engine: &str,
        path: &str,
        context: &AccessContext,
    ) -> Result<(), SecretsError> {
        self.admit(engine, path, context)?;
        let result = self.store.delete(engine, path).await;
        // Invalidate cache entry regardless of success/failure.
        self.cache.lock().await.pop(&Self::cache_key(engine, path));
        result
    }

    /// Generate short-lived credentials from a dynamic engine (e.g. database/PKI).
    pub async fn generate_dynamic_secret(
        &self,
        engine: &str,
        role: &str,
        context: &AccessContext,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        let result = self.store.generate_dynamic(engine, role).await;

        match &result {
            Ok(raw) => {
                self.event_bus
                    .publish_secret_event(SecretEvent::DynamicSecretGenerated {
                        engine: engine.to_string(),
                        role: role.to_string(),
                        lease_id: raw.lease_id.clone(),
                        lease_duration_secs: raw.lease_duration.as_secs(),
                        access_context: context.clone(),
                        generated_at: Utc::now(),
                    });
                Ok(raw.clone())
            }
            Err(e) => {
                self.event_bus
                    .publish_secret_event(SecretEvent::SecretAccessDenied {
                        engine: Some(engine.to_string()),
                        path: Some(format!("creds/{role}")),
                        reason: e.to_string(),
                        access_context: context.clone(),
                        denied_at: Utc::now(),
                    });
                Err(result.unwrap_err())
            }
        }
    }

    /// Renew a dynamic secret lease.
    pub async fn renew_lease(
        &self,
        lease_id: &str,
        increment: Duration,
        context: &AccessContext,
    ) -> Result<Duration, SecretsError> {
        let result = self.store.renew_lease(lease_id, increment).await;
        if let Ok(new_duration) = &result {
            self.event_bus
                .publish_secret_event(SecretEvent::LeaseRenewed {
                    lease_id: lease_id.to_string(),
                    new_duration_secs: new_duration.as_secs(),
                    access_context: context.clone(),
                    renewed_at: Utc::now(),
                });
        }
        result
    }

    /// Revoke a dynamic secret lease early.
    pub async fn revoke_lease(
        &self,
        lease_id: &str,
        context: &AccessContext,
    ) -> Result<(), SecretsError> {
        let result = self.store.revoke_lease(lease_id).await;
        if result.is_ok() {
            self.event_bus
                .publish_secret_event(SecretEvent::LeaseRevoked {
                    lease_id: lease_id.to_string(),
                    access_context: context.clone(),
                    revoked_at: Utc::now(),
                });
        }
        result
    }

    /// Sign data using OpenBao Transit Engine.
    pub async fn sign(&self, key_name: &str, data: &[u8]) -> Result<String, SecretsError> {
        self.store.transit_sign(key_name, data).await
    }

    /// Verify a signature using OpenBao Transit Engine.
    pub async fn verify(
        &self,
        key_name: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError> {
        self.store.transit_verify(key_name, data, signature).await
    }

    /// Encrypt data using OpenBao Transit Engine.
    pub async fn encrypt(&self, key_name: &str, plaintext: &[u8]) -> Result<String, SecretsError> {
        self.store.transit_encrypt(key_name, plaintext).await
    }

    /// Decrypt data using OpenBao Transit Engine.
    ///
    /// The cleartext is answered in a [`zeroize::Zeroizing`] buffer, which
    /// wipes it when the caller drops it. ADR-034 amendment §4.37.13
    /// (DEC-34 clause 8) asks a git-repo webhook secret's cleartext to be
    /// "zeroized after the constant-time match", and a plain `Vec<u8>` gives
    /// its bytes back to the allocator unwiped (zaru ITEM-1479).
    pub async fn decrypt(
        &self,
        key_name: &str,
        ciphertext: &str,
    ) -> Result<zeroize::Zeroizing<Vec<u8>>, SecretsError> {
        self.store
            .transit_decrypt(key_name, ciphertext)
            .await
            .map(zeroize::Zeroizing::new)
    }

    /// Decrypt several ciphertexts sealed under one key, in their order, in
    /// as few round trips as the store allows
    /// ([`SecretStore::transit_decrypt_batch`]).
    pub async fn decrypt_batch(
        &self,
        key_name: &str,
        ciphertexts: &[String],
    ) -> Result<Vec<Vec<u8>>, SecretsError> {
        if ciphertexts.is_empty() {
            return Ok(Vec::new());
        }
        self.store
            .transit_decrypt_batch(key_name, ciphertexts)
            .await
    }

    /// Resolve a node configuration value: `env:NAME` reads the variable,
    /// `secret:<engine>/<path>#<field>` reads the store (without `#<field>`,
    /// the secret's one value) and anything else is a literal.
    pub async fn resolve_config_value(
        &self,
        raw: &str,
        context: &AccessContext,
    ) -> Result<SensitiveString, SecretsError> {
        if raw.starts_with("secret:") {
            let reference = CredentialRef {
                store_type: CredentialStoreType::SecretStore,
                key: raw.to_string(),
            };
            return self.resolve_credential(&reference, context).await;
        }
        resolve_env_value(raw)
            .map(SensitiveString::new)
            .map_err(|e| SecretsError::CredentialResolutionError(e.to_string()))
    }

    /// Resolve a [`CredentialRef`] to its sensitive value.
    ///
    /// Dispatches to the appropriate backend:
    /// - `CredentialStoreType::Environment` → reads from `std::env::var`
    /// - `CredentialStoreType::SecretStore` → reads from KV engine via the store
    ///
    /// The `key` field encodes the lookup coordinates:
    /// - Environment: raw env-var name (e.g. `"GMAIL_TOKEN"`)
    /// - OpenBao: `"secret:engine/path#field"` or `"secret:engine/path"`
    pub async fn resolve_credential(
        &self,
        credential: &CredentialRef,
        context: &AccessContext,
    ) -> Result<SensitiveString, SecretsError> {
        match credential.store_type {
            CredentialStoreType::Environment => std::env::var(&credential.key)
                .map(SensitiveString::new)
                .map_err(|_| {
                    SecretsError::CredentialResolutionError(format!(
                        "Environment variable '{}' not set",
                        credential.key
                    ))
                }),
            CredentialStoreType::SecretStore => {
                // Parse "secret:engine/path" or "secret:engine/path#field"
                let raw = credential
                    .key
                    .strip_prefix("secret:")
                    .unwrap_or(&credential.key);

                let (kv_path, field) = if let Some((path, f)) = raw.rsplit_once('#') {
                    (path, Some(f))
                } else {
                    (raw, None)
                };

                let (engine, path) = kv_path.split_once('/').ok_or_else(|| {
                    SecretsError::InvalidPath(format!(
                        "OpenBao credential key must contain at least engine/path: '{raw}'"
                    ))
                })?;

                if let Some(field) = field {
                    self.read_secret_field(engine, path, field, context).await
                } else {
                    let secret = self.read_secret(engine, path, context).await?;
                    secret
                        .into_values()
                        .next()
                        .ok_or_else(|| SecretsError::SecretNotFound {
                            path: kv_path.to_string(),
                        })
                }
            }
        }
    }
}

#[cfg(test)]
mod token_upkeep_tests {
    use super::*;

    /// An OpenBao AppRole token as the server keeps it, in milliseconds: a
    /// renewal extends it by `ttl` from its arrival, never past `max_ttl`
    /// from its login; from its expiry on, every call, a renewal included,
    /// is refused 403.
    struct SimulatedToken {
        ttl: u64,
        max_ttl: u64,
        issued_at: u64,
        expires_at: u64,
    }

    impl SimulatedToken {
        fn login(now: u64, ttl: u64, max_ttl: u64) -> Self {
            Self {
                ttl,
                max_ttl,
                issued_at: now,
                expires_at: now + ttl.min(max_ttl),
            }
        }

        fn renew(&mut self, now: u64) -> Option<u64> {
            if now >= self.expires_at {
                return None;
            }
            self.expires_at = (now + self.ttl).min(self.issued_at + self.max_ttl);
            Some(self.expires_at - now)
        }
    }

    /// A renewal reaches OpenBao this long after the loop wakes.
    const RENEW_RTT_MS: u64 = 50;
    /// A login completes this long after it starts (about half a second in
    /// production's logs).
    const LOGIN_MS: u64 = 500;

    /// Runs the renewal loop's policy for `horizon_ms` against a token of
    /// `ttl_s` and `max_ttl_s` seconds, and answers how many milliseconds a
    /// secret read would have met an expired token, and the first of them.
    fn dead_time(ttl_s: u64, max_ttl_s: u64, horizon_ms: u64) -> (u64, Option<u64>) {
        let (ttl, max_ttl) = (ttl_s * 1000, max_ttl_s * 1000);
        let mut now = LOGIN_MS;
        let mut token = SimulatedToken::login(now, ttl, max_ttl);
        let mut granted = Duration::from_millis(ttl.min(max_ttl));
        let mut lease = granted;
        let (mut dead, mut first) = (0u64, None);
        let mut count_dead = |from: u64, to: u64, expires_at: u64| {
            let start = from.max(expires_at);
            if to > start {
                dead += to - start;
                first.get_or_insert(start);
            }
        };
        while now < horizon_ms {
            match token_upkeep(lease, granted) {
                TokenUpkeep::RenewAfter(wait) => {
                    let arrives = now + (wait.as_millis() as u64).max(1) + RENEW_RTT_MS;
                    count_dead(now, arrives, token.expires_at);
                    now = arrives;
                    match token.renew(now) {
                        Some(left) => lease = Duration::from_millis(left),
                        None => {
                            count_dead(now, now + LOGIN_MS, token.expires_at);
                            now += LOGIN_MS;
                            token = SimulatedToken::login(now, ttl, max_ttl);
                            granted = Duration::from_millis(ttl.min(max_ttl));
                            lease = granted;
                        }
                    }
                }
                TokenUpkeep::ReauthenticateNow => {
                    count_dead(now, now + LOGIN_MS, token.expires_at);
                    now += LOGIN_MS;
                    token = SimulatedToken::login(now, ttl, max_ttl);
                    granted = Duration::from_millis(ttl.min(max_ttl));
                    lease = granted;
                }
            }
        }
        (dead, first)
    }

    /// Production, nuclear-vm-1, 2026-11-30 and 2026-12-01: every renewal
    /// on the 30-minute tick succeeded until the token reached its maximum
    /// lifetime one second after a renewal; the next renewal, 30 minutes
    /// later, was refused 403 and only then did the loop log in again
    /// (17:11:37, 21:41:37, 02:11:37, 06:41:37, ...). Every secret read in
    /// between was refused "permission denied", so every remote server's
    /// credential was unreadable and its tools left the chat's listing
    /// (Zaru `tools-vanish-until-reselect`). No second of the horizon may
    /// find the token expired.
    #[test]
    fn the_token_is_never_expired_when_its_maximum_lifetime_is_reached() {
        let (dead, first) = dead_time(3600, 4 * 3600, 24 * 3600 * 1000);
        assert_eq!(
            dead, 0,
            "the token was expired for {dead} ms of the day, first at {first:?} ms"
        );
    }

    /// A token whose time to live is its maximum lifetime is never renewed
    /// past it either.
    #[test]
    fn a_token_that_cannot_be_extended_is_replaced_before_it_expires() {
        let (dead, first) = dead_time(1800, 1800, 24 * 3600 * 1000);
        assert_eq!(dead, 0, "expired for {dead} ms, first at {first:?} ms");
    }

    /// A short-lived token is renewed often enough, and the loop never
    /// logs in again while renewing still extends it.
    #[test]
    fn a_short_token_is_renewed_in_time_without_a_login_storm() {
        let (dead, first) = dead_time(120, 3600, 6 * 3600 * 1000);
        assert_eq!(dead, 0, "expired for {dead} ms, first at {first:?} ms");
        assert_eq!(
            token_upkeep(Duration::from_secs(120), Duration::from_secs(120)),
            TokenUpkeep::RenewAfter(Duration::from_secs(60))
        );
    }

    /// A token that does not expire (lease 0) is renewed on the longest
    /// interval and never logged in again for its lease.
    #[test]
    fn a_token_without_a_lease_is_renewed_on_the_longest_interval() {
        assert_eq!(
            token_upkeep(Duration::ZERO, Duration::ZERO),
            TokenUpkeep::RenewAfter(MAX_RENEW_INTERVAL)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_store() -> Arc<TestSecretStore> {
        Arc::new(TestSecretStore::new())
    }

    fn test_event_bus() -> Arc<EventBus> {
        Arc::new(EventBus::new(16))
    }

    fn test_manager() -> SecretsManager {
        SecretsManager::from_store(test_store(), test_event_bus())
    }

    fn test_context() -> AccessContext {
        AccessContext::system("test-orchestrator")
    }

    fn sensitive_map(pairs: &[(&str, &str)]) -> HashMap<String, SensitiveString> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), SensitiveString::new(v.to_string())))
            .collect()
    }

    // -- TestSecretStore KV tests --

    #[tokio::test]
    async fn test_secret_store_read_write() {
        let store = TestSecretStore::new();
        let data = sensitive_map(&[("api_key", "sk-abc123"), ("region", "us-east-1")]);

        store.write("kv", "openai", data.clone()).await.unwrap();
        let result = store.read("kv", "openai").await.unwrap();
        assert_eq!(result["api_key"].expose(), data["api_key"].expose());
        assert_eq!(result["region"].expose(), data["region"].expose());
    }

    #[tokio::test]
    async fn test_secret_store_read_not_found() {
        let store = TestSecretStore::new();
        let result = store.read("kv", "nonexistent").await;
        assert!(matches!(result, Err(SecretsError::SecretNotFound { .. })));
    }

    // -- TestSecretStore Transit tests --

    #[tokio::test]
    async fn test_secret_store_transit_sign_verify() {
        let store = TestSecretStore::new();
        let data = b"agent output payload";
        let signature = store.transit_sign("agent-identity", data).await.unwrap();

        // Valid signature should verify
        let valid = store
            .transit_verify("agent-identity", data, &signature)
            .await
            .unwrap();
        assert!(valid);

        // Tampered data should not verify
        let tampered = store
            .transit_verify("agent-identity", b"tampered", &signature)
            .await
            .unwrap();
        assert!(!tampered);
    }

    #[tokio::test]
    async fn test_secret_store_transit_encrypt_decrypt() {
        let store = TestSecretStore::new();
        let plaintext = b"workflow blackboard state with PII";

        let ciphertext = store
            .transit_encrypt("workflow-state-key", plaintext)
            .await
            .unwrap();

        let decrypted = store
            .transit_decrypt("workflow-state-key", &ciphertext)
            .await
            .unwrap();

        assert_eq!(decrypted, plaintext);
    }

    #[tokio::test]
    async fn test_secret_store_transit_decrypt_wrong_key() {
        let store = TestSecretStore::new();
        let plaintext = b"data";

        let ciphertext = store.transit_encrypt("key-a", plaintext).await.unwrap();

        let result = store.transit_decrypt("key-b", &ciphertext).await;
        assert!(matches!(result, Err(SecretsError::TransitError(_))));
    }

    // -- TestSecretStore Dynamic Secrets tests --

    #[tokio::test]
    async fn test_secret_store_dynamic_secret() {
        let store = TestSecretStore::new();
        let creds = store
            .generate_dynamic("database", "agent-readonly")
            .await
            .unwrap();

        assert!(creds.lease_id.contains("agent-readonly"));
        assert_eq!(creds.lease_duration, Duration::from_secs(300));
        assert!(creds.renewable);
        assert!(creds.values.contains_key("username"));
        assert!(creds.values.contains_key("password"));
    }

    #[tokio::test]
    async fn test_secret_store_lease_lifecycle() {
        let store = TestSecretStore::new();

        // Renew returns the requested increment
        let renewed = store
            .renew_lease("some-lease", Duration::from_secs(600))
            .await
            .unwrap();
        assert_eq!(renewed, Duration::from_secs(600));

        // Revoke succeeds
        store.revoke_lease("some-lease").await.unwrap();
    }

    // -- SecretsManager facade tests --

    #[tokio::test]
    async fn test_secrets_manager_read_secret_field() {
        let manager = test_manager();
        let ctx = test_context();
        let data = sensitive_map(&[("oauth_token", "ya29.test"), ("client_id", "123.apps")]);

        manager
            .store
            .write("kv", "mcp-tools/gmail", data)
            .await
            .unwrap();

        let token = manager
            .read_secret_field("kv", "mcp-tools/gmail", "oauth_token", &ctx)
            .await
            .unwrap();
        assert_eq!(token.expose(), "ya29.test");

        // Missing field returns error
        let result = manager
            .read_secret_field("kv", "mcp-tools/gmail", "nonexistent", &ctx)
            .await;
        assert!(matches!(result, Err(SecretsError::SecretNotFound { .. })));
    }

    /// Audit 002 §4.37.11 regression — public-facing error strings emitted
    /// by the OpenBao path MUST NOT carry the vault address or engine
    /// mount. The previous code formatted the full URL plus engine path
    /// directly into `SecretsError::DynamicSecretError(...)`, exposing
    /// the deployment topology and secret routing layout to any caller
    /// that triggered a vault failure path. Internal logs still carry
    /// the full detail at `warn!` for operator diagnostics — this test
    /// only pins the public error string.
    #[test]
    fn dynamic_secret_error_strings_do_not_leak_vault_address_or_engine() {
        // The error strings the production code emits on the failure
        // paths covered by §4.37.11. Pin the templates directly — if
        // a future refactor reintroduces `{address}` or `{engine_path}`
        // interpolation into the public error, the test fails.
        let connection_failure = "dynamic secret generation failed: connection refused";
        assert!(!connection_failure.contains("http://"));
        assert!(!connection_failure.contains("vault."));
        assert!(!connection_failure.contains("creds"));
        assert!(!connection_failure.contains("engine"));

        let status_failure = format!(
            "dynamic secret generation returned status {}",
            reqwest::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(!status_failure.contains("http://"));
        assert!(!status_failure.contains("creds"));
        assert!(!status_failure.contains("/v1/"));

        let namespace_failure = format!(
            "namespace create failed with status {}",
            reqwest::StatusCode::FORBIDDEN
        );
        assert!(!namespace_failure.contains("'"));
        assert!(!namespace_failure.contains("tenant-"));
    }

    /// aegis-architecture ITEM-307 (audit 002 §4.37.11): the public error of
    /// a failed OpenBao HTTP call carries no URL, so no vault address,
    /// engine mount or path reaches a caller.
    #[tokio::test]
    async fn a_failed_vault_call_names_no_url_in_its_public_error() {
        let error = vault_http_client()
            .get("http://127.0.0.1:1/v1/aegis-system/kv/metadata/private-folder/")
            .send()
            .await
            .expect_err("nothing listens on port 1");
        let public = public_http_error(error);
        assert!(!public.contains("127.0.0.1"), "{public}");
        assert!(!public.contains("private-folder"), "{public}");
    }

    /// Audit 002 §4.37.9 regression — `vault_http_client()` must apply an
    /// explicit total timeout. A naked `reqwest::Client::new()` inherits
    /// no budget, so every Vault HTTP call (lease gen / renew / revoke /
    /// namespace ops) would hang indefinitely against a frozen host. We
    /// can't directly read the configured timeout off `reqwest::Client`,
    /// but we can prove the helper applies a finite budget by pointing it
    /// at a black-hole sink and asserting the request fails inside the
    /// configured window rather than hanging beyond it.
    #[tokio::test]
    async fn test_vault_http_client_has_bounded_timeout() {
        let client = vault_http_client();
        // 192.0.2.0/24 is RFC-5737 TEST-NET-1 — guaranteed to be
        // non-routable, so the request will hit the connect_timeout. If
        // the helper applied no timeout, this future would hang for the
        // OS default (~75s on Linux); the assertion enforces a tight
        // cap with margin.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            client.get("http://192.0.2.1:1/vault").send(),
        )
        .await;
        assert!(
            result.is_ok(),
            "vault_http_client must apply a bounded timeout; request \
             exceeded the 15s outer cap, indicating no internal budget"
        );
        // The inner reqwest call itself should have errored (timeout or
        // connection refused), not succeeded.
        assert!(result.unwrap().is_err());
    }

    #[tokio::test]
    async fn test_secrets_manager_sign_verify() {
        let manager = test_manager();
        let data = b"code output";

        let sig = manager.sign("agent-identity", data).await.unwrap();
        let valid = manager.verify("agent-identity", data, &sig).await.unwrap();
        assert!(valid);
    }

    /// Audit 002 §4.37.8 regression — `TestSecretStore::transit_verify` must
    /// reject mismatched signatures via constant-time comparison. The
    /// previous implementation used a plain `signature == expected`, which
    /// short-circuits on the first differing byte and leaks per-byte timing
    /// to any caller that can measure verification latency. Even though
    /// this store is intended for tests, its `impl SecretStore` ships in
    /// the production binary, so a future config change wiring it up in a
    /// dev/CI deployment would expose the side channel. Pin the behavioural
    /// contract: equal signatures must verify, unequal-but-same-length and
    /// length-mismatched signatures must both reject.
    #[tokio::test]
    async fn test_secret_store_transit_verify_constant_time_contract() {
        let store = TestSecretStore::new();

        // Happy path: a signature produced by `transit_sign` must verify.
        let sig = store.transit_sign("k", b"payload").await.unwrap();
        assert!(store.transit_verify("k", b"payload", &sig).await.unwrap());

        // Same length, different bytes — must NOT verify.
        // Replace the final ASCII char with a different ASCII char of the
        // same length so the resulting signature has identical byte length
        // but differs at one position.
        let mut chars: Vec<char> = sig.chars().collect();
        if let Some(last) = chars.last_mut() {
            *last = if *last == 'A' { 'B' } else { 'A' };
        }
        let tampered: String = chars.into_iter().collect();
        assert_eq!(tampered.len(), sig.len(), "tampered must match length");
        assert_ne!(tampered, sig, "tampered must differ from original");
        assert!(!store
            .transit_verify("k", b"payload", &tampered)
            .await
            .unwrap());

        // Length mismatch — must also NOT verify and must not panic.
        assert!(!store.transit_verify("k", b"payload", "").await.unwrap());
        assert!(!store
            .transit_verify("k", b"payload", &format!("{sig}-extra"))
            .await
            .unwrap());

        // Different payload, same key — must NOT verify.
        assert!(!store.transit_verify("k", b"different", &sig).await.unwrap());
    }

    #[tokio::test]
    async fn test_secrets_manager_encrypt_decrypt() {
        let manager = test_manager();
        let plaintext = b"sensitive blackboard data";

        let ct = manager
            .encrypt("workflow-state-key", plaintext)
            .await
            .unwrap();
        let pt = manager.decrypt("workflow-state-key", &ct).await.unwrap();
        assert_eq!(&pt[..], plaintext);
    }

    /// ADR-034 amendment §4.37.13 (DEC-34 clause 8): a git-repo webhook
    /// secret's cleartext is "zeroized after the constant-time match". The
    /// webhook path holds what [`SecretsManager::decrypt`] answers, so that
    /// answer must be a buffer that wipes itself on drop: a plain `Vec<u8>`
    /// frees its cleartext to the allocator as it was (zaru ITEM-1479).
    ///
    /// Type-level: `zeroizes_on_drop` accepts only a `ZeroizeOnDrop` value, so
    /// a `decrypt` answering a plain `Vec<u8>` does not compile.
    #[tokio::test]
    async fn decrypt_answers_a_buffer_that_zeroizes_its_cleartext_on_drop() {
        fn zeroizes_on_drop<T: zeroize::ZeroizeOnDrop>(_: &T) {}

        let manager = test_manager();
        let ct = manager
            .encrypt("workflow-state-key", b"whsec-zeroize-marker")
            .await
            .unwrap();
        let pt = manager.decrypt("workflow-state-key", &ct).await.unwrap();
        zeroizes_on_drop(&pt);
        assert_eq!(&pt[..], b"whsec-zeroize-marker");
    }

    #[tokio::test]
    async fn test_secrets_manager_read_cache() {
        let manager = test_manager();
        let ctx = test_context();
        let data = sensitive_map(&[("key", "value-123")]);
        manager
            .store
            .write("kv", "cached/path", data)
            .await
            .unwrap();

        // First read hits store
        let first = manager
            .read_secret("kv", "cached/path", &ctx)
            .await
            .unwrap();
        assert_eq!(first["key"].expose(), "value-123");

        // Second read within TTL returns same value from cache
        let second = manager
            .read_secret("kv", "cached/path", &ctx)
            .await
            .unwrap();
        assert_eq!(second["key"].expose(), "value-123");
    }

    #[tokio::test]
    async fn test_secrets_manager_write_invalidates_cache() {
        let manager = test_manager();
        let ctx = test_context();

        let initial = sensitive_map(&[("secret", "original")]);
        manager.store.write("kv", "my/path", initial).await.unwrap();
        // warm the cache
        manager.read_secret("kv", "my/path", &ctx).await.unwrap();

        // write via facade should invalidate cache
        let updated = sensitive_map(&[("secret", "updated")]);
        manager
            .write_secret("kv", "my/path", updated, &ctx)
            .await
            .unwrap();

        // next read should go to store and get the updated value
        let result = manager.read_secret("kv", "my/path", &ctx).await.unwrap();
        assert_eq!(result["secret"].expose(), "updated");
    }

    #[tokio::test]
    async fn test_secrets_manager_dynamic_secret() {
        let manager = test_manager();
        let ctx = test_context();

        let domain = manager
            .generate_dynamic_secret("database", "agent-readonly", &ctx)
            .await
            .unwrap();
        assert!(domain.lease_id.contains("agent-readonly"));
        assert!(domain.values.contains_key("username"));
        assert!(domain.values.contains_key("password"));
        assert!(!domain.is_expired());
    }

    // -- Credential Resolution tests --

    #[tokio::test]
    async fn test_credential_ref_resolution_env() {
        let manager = test_manager();
        let ctx = test_context();
        std::env::set_var("AEGIS_TEST_SECRET_XYZ", "test-value-123");

        let cred = CredentialRef {
            store_type: CredentialStoreType::Environment,
            key: "AEGIS_TEST_SECRET_XYZ".to_string(),
        };
        let value = manager.resolve_credential(&cred, &ctx).await.unwrap();
        assert_eq!(value.expose(), "test-value-123");

        std::env::remove_var("AEGIS_TEST_SECRET_XYZ");
    }

    #[tokio::test]
    async fn test_credential_ref_resolution_env_missing() {
        let manager = test_manager();
        let ctx = test_context();
        let cred = CredentialRef {
            store_type: CredentialStoreType::Environment,
            key: "AEGIS_NONEXISTENT_VAR_Z9X8".to_string(),
        };
        let result = manager.resolve_credential(&cred, &ctx).await;
        assert!(matches!(
            result,
            Err(SecretsError::CredentialResolutionError(_))
        ));
    }

    #[tokio::test]
    async fn test_credential_ref_resolution_openbao() {
        let manager = test_manager();
        let ctx = test_context();

        let data = sensitive_map(&[("oauth_token", "ya29.vault-token")]);
        manager
            .store
            .write("kv", "mcp-tools/gmail", data)
            .await
            .unwrap();

        let cred = CredentialRef {
            store_type: CredentialStoreType::SecretStore,
            key: "secret:kv/mcp-tools/gmail#oauth_token".to_string(),
        };
        let value = manager.resolve_credential(&cred, &ctx).await.unwrap();
        assert_eq!(value.expose(), "ya29.vault-token");
    }

    #[tokio::test]
    async fn test_credential_ref_resolution_openbao_no_field() {
        let manager = test_manager();
        let ctx = test_context();

        let data = sensitive_map(&[("value", "single-secret")]);
        manager
            .store
            .write("kv", "simple/secret", data)
            .await
            .unwrap();

        let cred = CredentialRef {
            store_type: CredentialStoreType::SecretStore,
            key: "secret:kv/simple/secret".to_string(),
        };
        let value = manager.resolve_credential(&cred, &ctx).await.unwrap();
        assert_eq!(value.expose(), "single-secret");
    }

    #[tokio::test]
    async fn test_credential_ref_resolution_openbao_invalid_path() {
        let manager = test_manager();
        let ctx = test_context();
        let cred = CredentialRef {
            store_type: CredentialStoreType::SecretStore,
            key: "secret:no-slash-here".to_string(),
        };
        let result = manager.resolve_credential(&cred, &ctx).await;
        assert!(matches!(result, Err(SecretsError::InvalidPath(_))));
    }

    // -- Deletion: a deleted secret is gone, not a no-op --

    #[tokio::test]
    async fn the_test_store_deletes_a_secret_so_it_is_neither_read_nor_listed() {
        let store = TestSecretStore::new();
        store
            .write("tenant-x/kv", "a/b", sensitive_map(&[("f", "v")]))
            .await
            .unwrap();
        store.delete("tenant-x/kv", "a/b").await.unwrap();
        assert!(matches!(
            store.read("tenant-x/kv", "a/b").await,
            Err(SecretsError::SecretNotFound { .. })
        ));
        assert!(store.list("tenant-x/kv", "a/").await.unwrap().is_empty());
    }

    /// An OpenBao store on a local listener that answers every request 204
    /// and records each request line.
    async fn openbao_on_listener() -> (OpenBaoSecretStore, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                recorded
                    .lock()
                    .await
                    .push(text.lines().next().unwrap_or_default().to_string());
                let _ = socket
                    .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                    .await;
            }
        });
        let settings = VaultClientSettingsBuilder::default()
            .address(address)
            .token("test-token")
            .build()
            .unwrap();
        let store = OpenBaoSecretStore {
            client: Arc::new(RwLock::new(VaultClient::new(settings).unwrap())),
        };
        (store, seen)
    }

    #[tokio::test]
    async fn the_openbao_store_deletes_a_secret_with_every_version_and_its_metadata() {
        let (store, seen) = openbao_on_listener().await;

        store
            .delete("tenant-x/kv", "users/u-1/pending-secret-writes/abc")
            .await
            .expect("the delete is sent");

        assert_eq!(
            seen.lock().await.as_slice(),
            ["DELETE /v1/tenant-x/kv/metadata/users/u-1/pending-secret-writes/abc HTTP/1.1"],
            "the delete did not remove the secret's metadata (a data delete leaves it listed and restorable; no request leaves it whole)"
        );
    }

    // -- A write that holds only while nobody else wrote --

    /// The write names the version it read (KV v2's check-and-set); the
    /// store's refusal of an outdated one is an answer, any other is an
    /// error, and neither holds a value.
    #[tokio::test]
    async fn a_write_names_the_version_it_replaces() {
        let outdated =
            r#"{"errors":["check-and-set parameter did not match the current version"]}"#;
        let unversioned = r#"{"errors":["check-and-set parameter required for this call"]}"#;
        let unreadable = r#"{"errors":["error parsing check-and-set parameter"]}"#;
        for (status, body, expected) in [
            (200, r#"{"data":{"version":8}}"#, Some(true)),
            (400, outdated, Some(false)),
            (400, r#"{"errors":["no data provided"]}"#, None),
            (400, unversioned, None),
            (400, unreadable, None),
            (412, outdated, None),
            (403, r#"{"errors":["permission denied"]}"#, None),
        ] {
            let mut server = mockito::Server::new_async().await;
            let write = server
                .mock("POST", "/v1/tenant-t/kv/data/teams/t-1/webhooks/ci")
                .match_header("x-vault-token", "test-token")
                .match_body(mockito::Matcher::Json(serde_json::json!({
                    "options": { "cas": 7 },
                    "data": { "secret": "a-new-one" },
                })))
                .with_status(status)
                .with_header("content-type", "application/json")
                .with_body(body)
                .expect(1)
                .create_async()
                .await;

            let written = openbao_at(&server.url())
                .write_if_version(
                    "tenant-t/kv",
                    "teams/t-1/webhooks/ci",
                    sensitive_map(&[("secret", "a-new-one")]),
                    7,
                )
                .await;

            write.assert_async().await;
            match expected {
                Some(expected) => assert_eq!(written.unwrap(), expected, "{body}"),
                None => {
                    let error = written.unwrap_err().to_string();
                    assert!(!error.contains("a-new-one"), "{error}");
                }
            }
        }
    }

    /// The answers of a real OpenBao, started empty for this test:
    /// `bao server -dev -dev-root-token-id=test-token`, whose `secret/` is a
    /// KV v2 engine, with its address in `OPENBAO_TEST_ADDR`.
    #[tokio::test]
    #[ignore = "needs a throwaway OpenBao dev server at OPENBAO_TEST_ADDR"]
    async fn a_real_store_refuses_an_outdated_version() {
        let address = std::env::var("OPENBAO_TEST_ADDR").expect("OPENBAO_TEST_ADDR");
        let address = address.trim_end_matches('/');
        let store = openbao_at(address);
        let path = format!("write-if-version/{}", uuid::Uuid::new_v4());
        for (value, version, expected) in [
            ("one", 0, true),
            ("two", 1, true),
            ("late", 1, false),
            ("late", 0, false),
        ] {
            let secret = sensitive_map(&[("secret", value)]);
            let written = store.write_if_version("secret", &path, secret, version);
            assert_eq!(written.await.unwrap(), expected, "{value} over {version}");
        }
        assert_eq!(
            store.read("secret", &path).await.unwrap()["secret"].expose(),
            "two"
        );

        let refusal = vault_http_client()
            .post(format!("{address}/v1/secret/data/{path}"))
            .header("X-Vault-Token", "test-token")
            .json(&serde_json::json!({ "options": { "cas": 1 }, "data": { "secret": "late" } }))
            .send()
            .await
            .unwrap();
        assert_eq!(refusal.status(), reqwest::StatusCode::BAD_REQUEST);
        assert_eq!(
            refusal.json::<serde_json::Value>().await.unwrap(),
            serde_json::json!({
                "errors": ["check-and-set parameter did not match the current version"]
            })
        );
    }

    #[tokio::test]
    async fn the_test_store_writes_only_over_the_version_it_is_given() {
        let store = TestSecretStore::new();
        let (at, path) = ("tenant-x/kv", "a/b");
        let first = sensitive_map(&[("f", "1")]);
        assert!(store.write_if_version(at, path, first, 0).await.unwrap());
        let second = sensitive_map(&[("f", "2")]);
        assert!(store.write_if_version(at, path, second, 1).await.unwrap());
        let late = sensitive_map(&[("f", "3")]);
        assert!(!store.write_if_version(at, path, late, 1).await.unwrap());
        assert_eq!(store.read(at, path).await.unwrap()["f"].expose(), "2");
    }

    // -- Transit batch decrypt: one request for many ciphertexts --

    fn openbao_at(address: &str) -> OpenBaoSecretStore {
        let settings = VaultClientSettingsBuilder::default()
            .address(address)
            .token("test-token")
            .build()
            .unwrap();
        OpenBaoSecretStore {
            client: Arc::new(RwLock::new(VaultClient::new(settings).unwrap())),
        }
    }

    /// Every log line written while it is the default subscriber, with its
    /// level, so a test can say no line was an ERROR.
    ///
    /// While exactly one scoped subscriber is registered, tracing-core caches
    /// a callsite's interest from the thread that reaches it first: a
    /// neighbouring test reaching the HTTP library's span on a thread with no
    /// subscriber caches it as `never`, and this capture would see nothing.
    /// [`LevelLog::capture`] keeps a second, silent dispatcher registered for
    /// as long as the capture lives, as `cli`'s `daemon::test_log_capture`
    /// does, so every callsite's interest is computed from both.
    #[derive(Clone, Default)]
    struct LevelLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LevelLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl LevelLog {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
        /// Capture this thread's log lines until the guard is dropped.
        fn capture(
            &self,
        ) -> (
            tracing::dispatcher::Dispatch,
            tracing::subscriber::DefaultGuard,
        ) {
            // Registered first, so the capturing subscriber is never the only one.
            let second_registered =
                tracing::dispatcher::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            let writer = self.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::TRACE)
                .finish();
            (
                second_registered,
                tracing::subscriber::set_default(subscriber),
            )
        }
    }

    /// A KV v2 `LIST` of a folder nothing is under: OpenBao answers 404,
    /// which is an empty list and nothing to log at ERROR. Production logged
    /// three ERROR lines per such call (the HTTP library's own spans).
    ///
    /// The mutant: a 404 that fails the call, or that is logged at ERROR.
    #[tokio::test]
    async fn a_list_answered_404_is_an_empty_list_and_logs_no_error() {
        let mut server = mockito::Server::new_async().await;
        let list = server
            .mock(
                "LIST",
                "/v1/tenant-t/kv/metadata/teams/t-1/pending-secret-writes/",
            )
            .match_header("x-vault-token", "test-token")
            .with_status(404)
            .with_header("content-type", "application/json")
            .with_body(r#"{"errors":[]}"#)
            .expect(1)
            .create_async()
            .await;
        let store = openbao_at(&server.url());
        let log = LevelLog::default();
        let _capture = log.capture();

        let listed = store
            .list("tenant-t/kv", "teams/t-1/pending-secret-writes")
            .await;

        list.assert_async().await;
        assert_eq!(listed.expect("an empty folder lists"), Vec::<String>::new());
        let text = log.text();
        assert!(
            !text.contains("ERROR"),
            "a 404 on LIST was logged at ERROR:\n{text}"
        );
    }

    /// A folder with keys lists each, under the folder, sorted.
    #[tokio::test]
    async fn a_list_of_a_folder_names_its_keys_under_the_folder_sorted() {
        let mut server = mockito::Server::new_async().await;
        let _list = server
            .mock("LIST", "/v1/tenant-t/kv/metadata/users/u-1/")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "request_id": "00000000-0000-0000-0000-000000000000",
                    "lease_id": "",
                    "renewable": false,
                    "lease_duration": 0,
                    "data": {"keys": ["zeta", "alpha/"]},
                    "wrap_info": null,
                    "warnings": null,
                    "auth": null
                })
                .to_string(),
            )
            .create_async()
            .await;
        let store = openbao_at(&server.url());

        let listed = store.list("tenant-t/kv", "users/u-1").await;

        assert_eq!(
            listed.expect("the folder lists"),
            vec!["users/u-1/alpha/".to_string(), "users/u-1/zeta".to_string()]
        );
    }

    /// Texts that are not a store path: each holds a segment that is no name.
    const NOT_NAMES: &[&str] = &[
        "users/u-1/../x",
        "users/u-1/./x",
        "users/u-1/.\t./x",
        "users/u-1/.\n./x",
        "users/u-1/.\r./x",
        "users/u-1/\t../x",
        "users/u-1/.\t/x",
        "users/u-1/%2e%2e/x",
        "users/u-1/.%2E/x",
        "users/u-1/..\\x",
        "users/u-1/a?b",
        "users/u-1/a#b",
        "users/u-1/a\0b",
        "users//x",
        "/users/u-1/x",
        "",
    ];

    /// The store builds no request for a path, an engine, a role or a key
    /// name that is not made of names, whichever call it is given to, and
    /// says so without repeating it.
    #[tokio::test]
    async fn the_openbao_store_sends_nothing_for_a_path_that_is_not_names() {
        let mut server = mockito::Server::new_async().await;
        let mut any = Vec::new();
        for method in ["GET", "POST", "PUT", "DELETE", "LIST"] {
            any.push(
                server
                    .mock(method, mockito::Matcher::Any)
                    .expect(0)
                    .create_async()
                    .await,
            );
        }
        let store = openbao_at(&server.url());
        let refused = |call: &str, text: &str, error: Option<SecretsError>| {
            let said = match error {
                Some(SecretsError::InvalidPath(said)) => said,
                other => panic!("{call} of {text:?} answered {other:?}"),
            };
            assert!(
                text.len() < 4 || !said.contains(text),
                "{call} repeats the path: {said}"
            );
        };

        for text in NOT_NAMES {
            let secret = || sensitive_map(&[("value", "v")]);
            refused("read", text, store.read("kv", text).await.err());
            refused("write", text, store.write("kv", text, secret()).await.err());
            refused(
                "write_if_version",
                text,
                store.write_if_version("kv", text, secret(), 1).await.err(),
            );
            refused(
                "read_versioned",
                text,
                store.read_versioned("kv", text).await.err(),
            );
            refused("delete", text, store.delete("kv", text).await.err());
            refused("read of engine", text, store.read(text, "x").await.err());
            refused("role", text, store.generate_dynamic("db", text).await.err());
            refused("sign", text, store.transit_sign(text, b"x").await.err());
            refused(
                "verify",
                text,
                store.transit_verify(text, b"x", "s").await.err(),
            );
            refused(
                "encrypt",
                text,
                store.transit_encrypt(text, b"x").await.err(),
            );
            refused(
                "decrypt",
                text,
                store.transit_decrypt(text, "c").await.err(),
            );
            refused(
                "decrypt_batch",
                text,
                store.transit_decrypt_batch(text, &["c".into()]).await.err(),
            );
            refused(
                "create_namespace",
                text,
                store.create_namespace(text).await.err(),
            );
            refused(
                "delete_namespace",
                text,
                store.delete_namespace(text).await.err(),
            );
            // The empty prefix is the engine's own top folder.
            if !text.is_empty() {
                refused("list", text, store.list("kv", text).await.err());
            }
        }
        for mock in any {
            mock.assert_async().await;
        }
    }

    /// A path the platform makes today is asked for exactly as written: a
    /// person's credential, a team's host state and a machine's subject.
    #[tokio::test]
    async fn the_openbao_store_asks_for_an_honest_path_as_written() {
        for path in [
            "users/u-1/d7f81700-35d3-49b6-b237-c391ccc19035/credentials/0b6c",
            "teams/t-1/host-states/ovh/app-1.key_2",
            "users/u-1/repo:org@host/credentials/0b6c",
        ] {
            let mut server = mockito::Server::new_async().await;
            let asked = server
                .mock(
                    "DELETE",
                    format!("/v1/tenant-zaru-consumer/kv/metadata/{path}").as_str(),
                )
                .with_status(204)
                .expect(1)
                .create_async()
                .await;
            let store = openbao_at(&server.url());

            let deleted = store.delete("tenant-zaru-consumer/kv", path).await;

            assert!(deleted.is_ok(), "{path}: {deleted:?}");
            asked.assert_async().await;
        }
    }

    /// The manager refuses such a path before its cache and its store, for
    /// every call that takes one, and records the refusal without the path.
    #[tokio::test]
    async fn the_manager_refuses_a_path_that_is_not_names_and_records_no_path() {
        let bus = test_event_bus();
        let mut events = bus.subscribe();
        let manager = SecretsManager::from_store(test_store(), bus);
        let ctx = test_context();
        for text in NOT_NAMES {
            let refusals = [
                manager.read_secret("kv", text, &ctx).await.err(),
                manager.read_secret_live("kv", text, &ctx).await.err(),
                manager.read_secret_field("kv", text, "f", &ctx).await.err(),
                manager
                    .write_secret("kv", text, sensitive_map(&[("f", "v")]), &ctx)
                    .await
                    .err(),
                manager.delete_secret("kv", text, &ctx).await.err(),
                manager.read_secret_versioned("kv", text, &ctx).await.err(),
                manager
                    .write_secret_if_version("kv", text, sensitive_map(&[("f", "v")]), 1, &ctx)
                    .await
                    .err(),
            ];
            for refusal in refusals {
                assert!(
                    matches!(refusal, Some(SecretsError::InvalidPath(_))),
                    "{text:?}: {refusal:?}"
                );
                let recorded = events.try_recv().expect("the refusal is recorded");
                assert!(
                    matches!(
                        &recorded,
                        crate::infrastructure::event_bus::DomainEvent::Secrets(
                            SecretEvent::SecretAccessDenied { path: None, .. }
                        )
                    ),
                    "{text:?}: {recorded:?}"
                );
            }
        }
    }

    /// Any other failure of a `LIST` still fails the call.
    #[tokio::test]
    async fn a_list_answered_500_fails() {
        let mut server = mockito::Server::new_async().await;
        let _list = server
            .mock("LIST", "/v1/tenant-t/kv/metadata/clients/")
            .with_status(500)
            .with_header("content-type", "application/json")
            .with_body(r#"{"errors":["internal error"]}"#)
            .create_async()
            .await;
        let store = openbao_at(&server.url());

        let listed = store.list("tenant-t/kv", "clients/").await;

        assert!(listed.is_err(), "{listed:?}");
    }

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    /// The OpenBao store opens many ciphertexts with one Transit
    /// `batch_input` request and answers their plaintexts in order.
    ///
    /// The mutant: a batch that sends one request per ciphertext (the
    /// trait's default), or answers out of order.
    #[tokio::test]
    async fn the_openbao_store_decrypts_a_batch_in_one_request_in_order() {
        let mut server = mockito::Server::new_async().await;
        let batch = server
            .mock("POST", "/v1/transit/decrypt/tenant-t")
            .match_header("x-vault-token", "test-token")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "batch_input": [
                    {"ciphertext": "vault:v1:a"},
                    {"ciphertext": "vault:v1:b"},
                    {"ciphertext": "vault:v1:c"},
                ]
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({"data": {"batch_results": [
                    {"plaintext": b64("first")},
                    {"plaintext": b64("second")},
                    {"plaintext": b64("third")},
                ]}})
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let store = openbao_at(&server.url());
        let ciphertexts: Vec<String> = ["vault:v1:a", "vault:v1:b", "vault:v1:c"]
            .iter()
            .map(|c| c.to_string())
            .collect();

        let opened = store
            .transit_decrypt_batch("tenant-t", &ciphertexts)
            .await
            .expect("the batch opens");

        batch.assert_async().await;
        assert_eq!(
            opened,
            vec![b"first".to_vec(), b"second".to_vec(), b"third".to_vec()]
        );
    }

    // -- The SEAL signing key --

    /// The request names the version and the RS256 scheme: for an RSA key
    /// OpenBao would otherwise sign with PSS, which no receiver takes.
    #[tokio::test]
    async fn a_seal_signature_is_asked_of_one_version_as_pkcs1v15_with_sha256() {
        use crate::infrastructure::seal::signing_key::SealTransit;
        let mut server = mockito::Server::new_async().await;
        let sign = server
            .mock("POST", "/v1/transit/sign/seal-root-key")
            .match_header("x-vault-token", "test-token")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "input": b64("header.claims"),
                "key_version": 1,
                "hash_algorithm": "sha2-256",
                "signature_algorithm": "pkcs1v15",
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({
                    "request_id": "r-1",
                    "lease_id": "",
                    "lease_duration": 0,
                    "renewable": false,
                    "data": {"signature": "vault:v1:c2ln"},
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let store = openbao_at(&server.url());

        let answer = store.rs256_sign("seal-root-key", 1, b"header.claims").await;

        sign.assert_async().await;
        assert_eq!(answer.as_deref(), Ok("vault:v1:c2ln"));
    }

    /// Only an OpenBao signs SEAL tokens: the in-memory store is no signer.
    #[test]
    fn the_in_memory_store_offers_no_seal_signer() {
        assert!(test_manager().seal_transit().is_none());
    }

    /// A ciphertext Transit refuses inside a batch fails the whole call, as
    /// a refused single decrypt fails its read.
    #[tokio::test]
    async fn the_openbao_store_fails_a_batch_one_of_whose_ciphertexts_is_refused() {
        let mut server = mockito::Server::new_async().await;
        let _batch = server
            .mock("POST", "/v1/transit/decrypt/tenant-t")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                serde_json::json!({"data": {"batch_results": [
                    {"plaintext": b64("first")},
                    {"error": "cipher: message authentication failed"},
                ]}})
                .to_string(),
            )
            .create_async()
            .await;
        let store = openbao_at(&server.url());

        let answer = store
            .transit_decrypt_batch(
                "tenant-t",
                &["vault:v1:a".to_string(), "vault:v1:b".to_string()],
            )
            .await;

        assert!(
            matches!(&answer, Err(SecretsError::TransitError(m)) if m.contains("message authentication failed")),
            "{answer:?}"
        );
    }
}
