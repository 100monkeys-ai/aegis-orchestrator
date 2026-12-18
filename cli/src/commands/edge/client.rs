// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The REST reads of `aegis edge *` (hosts, groups, fleet preview and
//! runs). They act in the session's workspace, as every other command does
//! ([`crate::auth::api_client`]): the API the session signed in to (or
//! `--host`), the session's key as the bearer, and, in a team workspace,
//! its tenant as `X-Tenant-Id`.

use anyhow::{anyhow, Context, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::daemon::DaemonClient;

pub struct EdgeApiClient {
    api: DaemonClient,
}

impl EdgeApiClient {
    /// A client of the API at `host`:`port` in the session's workspace.
    pub async fn for_session(host: &str, port: u16) -> Result<Self> {
        Ok(Self::new(crate::auth::api_client(host, port).await?))
    }

    pub(crate) fn new(api: DaemonClient) -> Self {
        Self { api }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.api.base_url().trim_end_matches('/'))
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = self
            .api
            .request(reqwest::Method::GET, self.url(path))
            .send()
            .await
            .with_context(|| format!("GET {path}"))?;
        Self::decode(resp).await
    }

    pub async fn post<B: Serialize, T: DeserializeOwned>(&self, path: &str, body: &B) -> Result<T> {
        let resp = self
            .api
            .request(reqwest::Method::POST, self.url(path))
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
}
