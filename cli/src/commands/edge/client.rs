// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Shared HTTP client helper for `aegis edge *` operator subcommands.
//!
//! Resolves the orchestrator base URL from (in order):
//!   * `AEGIS_API_URL` env var,
//!   * `AEGIS_CONTROLLER_ENDPOINT` env var,
//!   * the active profile's `env` field (from `~/.aegis/auth.json`),
//!   * the local default `http://127.0.0.1:8080`.
//!
//! Authentication header (`Authorization: Bearer <access_key>`) is supplied by
//! the active profile when present. The orchestrator's `tenant_context_middleware`
//! reads the canonical `X-Tenant-Id` header (per ADR-100/-111); the helper
//! injects it from `AEGIS_EFFECTIVE_TENANT` (kept as the env var name for
//! operator ergonomics) or fails with a typed error so the caller can surface
//! a useful message.

use anyhow::{anyhow, Context, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::auth::load_store;

/// Canonical tenant header consumed by `tenant_context_middleware` per
/// ADR-100/-111. Centralized so the value cannot drift between the request
/// builder and the regression suite.
pub(crate) const TENANT_HEADER: &str = "x-tenant-id";

/// Insert the canonical tenant header into a `HeaderMap`. Extracted so the
/// regression test can assert the exact header name without standing up the
/// full `from_env` constructor.
pub(crate) fn insert_tenant_header(headers: &mut HeaderMap, tenant: &str) -> Result<()> {
    let name = HeaderName::from_static(TENANT_HEADER);
    headers.insert(
        name,
        HeaderValue::from_str(tenant).context("invalid AEGIS_EFFECTIVE_TENANT")?,
    );
    Ok(())
}

pub struct EdgeApiClient {
    base_url: String,
    inner: reqwest::Client,
    headers: HeaderMap,
}

impl EdgeApiClient {
    pub fn from_env() -> Result<Self> {
        let store = load_store().ok();
        let profile = store
            .as_ref()
            .and_then(|s| s.profiles.get(&s.active_profile));
        let base_url = std::env::var("AEGIS_API_URL")
            .or_else(|_| std::env::var("AEGIS_CONTROLLER_ENDPOINT"))
            .or_else(|_| {
                profile
                    .map(|p| {
                        if p.env.starts_with("http") {
                            p.env.clone()
                        } else {
                            format!("https://{}", p.env)
                        }
                    })
                    .ok_or(std::env::VarError::NotPresent)
            })
            .unwrap_or_else(|_| "http://127.0.0.1:8080".to_string());

        let tenant = std::env::var("AEGIS_EFFECTIVE_TENANT").map_err(|_| {
            anyhow!("AEGIS_EFFECTIVE_TENANT env var is required for /v1/edge/* calls")
        })?;
        Self::from_parts(base_url, profile, &tenant)
    }

    /// A client for `base_url` presenting `profile`'s access key, when there
    /// is one, as the bearer token, for `tenant`.
    pub(crate) fn from_parts(
        base_url: String,
        profile: Option<&crate::auth::AegisProfile>,
        tenant: &str,
    ) -> Result<Self> {
        let mut headers = HeaderMap::new();
        if let Some(profile) = profile {
            // Read to send as the bearer header.
            if let Ok(value) =
                HeaderValue::from_str(&format!("Bearer {}", profile.access_key.expose()))
            {
                headers.insert(AUTHORIZATION, value);
            }
        }
        insert_tenant_header(&mut headers, tenant)?;

        Ok(Self {
            base_url,
            inner: reqwest::Client::new(),
            headers,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url.trim_end_matches('/'))
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = self
            .inner
            .get(self.url(path))
            .headers(self.headers.clone())
            .send()
            .await
            .with_context(|| format!("GET {path}"))?;
        Self::decode(resp).await
    }

    pub async fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        let resp = self
            .inner
            .post(self.url(path))
            .headers(self.headers.clone())
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {path}"))?;
        Self::decode(resp).await
    }

    async fn decode<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
        let status = resp.status();
        let bytes = resp.bytes().await.context("read body")?;
        if !status.is_success() {
            let body = String::from_utf8_lossy(&bytes);
            return Err(anyhow!("{status}: {body}"));
        }
        serde_json::from_slice(&bytes)
            .with_context(|| format!("decode response: {}", String::from_utf8_lossy(&bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type SeenAuth = std::sync::Arc<std::sync::Mutex<Option<(String, Option<String>)>>>;

    async fn record_auth(
        axum::extract::State(seen): axum::extract::State<SeenAuth>,
        uri: axum::http::Uri,
        headers: axum::http::HeaderMap,
    ) -> axum::Json<serde_json::Value> {
        *seen.lock().unwrap() = Some((
            uri.path().to_string(),
            headers
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
        ));
        axum::Json(serde_json::json!({}))
    }

    /// A request from the edge CLI client carries the profile's access key,
    /// exactly as held, as its bearer token.
    #[tokio::test]
    async fn edge_client_sends_the_access_key_as_held() {
        let seen: SeenAuth = Default::default();
        let app = axum::Router::new()
            .route("/v1/edge/hosts", axum::routing::get(record_auth))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let profile = crate::auth::AegisProfile {
            name: "default".to_string(),
            env: "dev.example.com".to_string(),
            realm: "zaru-consumer".to_string(),
            workspace: None,
            client_id: "aegis-cli".to_string(),
            access_key: "Mk7-edge-client-access-key-marker".into(),
            refresh_key: "refresh".into(),
            expires_at: chrono::Utc::now(),
            roles: vec![],
            scopes: vec![],
        };
        let client =
            EdgeApiClient::from_parts(format!("http://{addr}"), Some(&profile), "tenant-1")
                .unwrap();

        let _: serde_json::Value = client.get("/v1/edge/hosts").await.expect("served");

        let (path, auth) = seen.lock().unwrap().clone().expect("the request arrived");
        assert_eq!(path, "/v1/edge/hosts");
        assert_eq!(
            auth.as_deref(),
            Some("Bearer Mk7-edge-client-access-key-marker"),
            "the edge client presented a different bearer token than the access key held"
        );
    }

    type SeenTenant = std::sync::Arc<std::sync::Mutex<Vec<(Option<String>, Option<String>)>>>;

    async fn record_tenant(
        axum::extract::State(seen): axum::extract::State<SeenTenant>,
        headers: axum::http::HeaderMap,
    ) -> axum::Json<serde_json::Value> {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        seen.lock()
            .unwrap()
            .push((header("x-tenant-id"), header("authorization")));
        axum::Json(serde_json::json!({ "runs": [] }))
    }

    /// Regression: `aegis edge fleet runs` (and preview, `edge ls`, `edge
    /// group ls`) refused to run without `AEGIS_EFFECTIVE_TENANT`. The edge
    /// reads act in the session's workspace, as every other command does:
    /// the person's own sends no tenant header, a team's sends its tenant
    /// id as `X-Tenant-Id`, with the session's key as the bearer.
    #[tokio::test]
    async fn edge_reads_act_in_the_session_workspace() {
        std::env::remove_var("AEGIS_EFFECTIVE_TENANT");
        let seen: SeenTenant = Default::default();
        let app = axum::Router::new()
            .route("/v1/edge/fleet/runs", axum::routing::get(record_tenant))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let api = || {
            crate::daemon::DaemonClient::new("127.0.0.1", port)
                .unwrap()
                .with_auth("Mk7-session-key-marker".to_string())
        };

        let personal = EdgeApiClient::new(api().with_tenant(None));
        let _: serde_json::Value = personal.get("/v1/edge/fleet/runs").await.expect("served");
        let team = EdgeApiClient::new(
            api().with_tenant(Some("t-465fa94f-36a6-464b-b82d-88f2bc07b03e".to_string())),
        );
        let _: serde_json::Value = team.get("/v1/edge/fleet/runs").await.expect("served");

        let bearer = Some("Bearer Mk7-session-key-marker".to_string());
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                (None, bearer.clone()),
                (
                    Some("t-465fa94f-36a6-464b-b82d-88f2bc07b03e".to_string()),
                    bearer
                ),
            ]
        );
    }

    /// Regression: the CLI used to send `X-Effective-Tenant`, which the
    /// orchestrator's `tenant_context_middleware` does not read — every
    /// `aegis edge ls`/`tag` call produced a 400 from the missing-tenant
    /// rejection path. The canonical contract per ADR-100/-111 is
    /// `X-Tenant-Id`. This test pins the constant and the insertion helper
    /// so a future "rename" cannot silently regress edge ops.
    #[test]
    fn tenant_header_uses_canonical_x_tenant_id() {
        assert_eq!(TENANT_HEADER, "x-tenant-id");

        let mut headers = HeaderMap::new();
        insert_tenant_header(&mut headers, "t-consumer").expect("inject tenant header");

        assert_eq!(
            headers.get("x-tenant-id").and_then(|v| v.to_str().ok()),
            Some("t-consumer"),
            "must inject the canonical X-Tenant-Id header consumed by \
             tenant_context_middleware"
        );
        assert!(
            headers.get("x-effective-tenant").is_none(),
            "must NOT emit the obsolete X-Effective-Tenant header — the \
             orchestrator middleware ignores it and this header drift was \
             the original bug"
        );
    }
}
