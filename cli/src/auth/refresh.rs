// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use anyhow::{Context, Result};
use chrono::Utc;
use serde::Deserialize;

use super::profile::AegisProfile;
use super::realm::{oidc_base, Realm};

const CLIENT_ID: &str = "aegis-cli";

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// The OpenID Connect endpoints of the realm `profile` was signed in on.
pub(crate) fn profile_oidc_base(profile: &AegisProfile) -> Result<String> {
    Ok(oidc_base(
        &format!("https://auth.{}", profile.env),
        Realm::from_slug(&profile.realm)?,
    ))
}

pub async fn refresh_token(profile: &AegisProfile) -> Result<AegisProfile> {
    refresh_token_at(&profile_oidc_base(profile)?, profile).await
}

/// Refresh against the OpenID Connect endpoints under `auth_base`.
pub(crate) async fn refresh_token_at(
    auth_base: &str,
    profile: &AegisProfile,
) -> Result<AegisProfile> {
    // Audit 002 §4.37.9 — bound the refresh wait on a frozen IdP.
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("reqwest client must build");

    let resp = client
        .post(format!("{auth_base}/token"))
        .form(&[
            ("client_id", CLIENT_ID),
            ("grant_type", "refresh_token"),
            // Read to send the refresh grant to the auth server.
            ("refresh_token", profile.refresh_key.expose()),
        ])
        .send()
        .await
        .context("Failed to contact auth server for token refresh")?;

    let token: TokenResponse = resp
        .json()
        .await
        .context("Failed to parse token refresh response")?;

    if let Some(ref error) = token.error {
        let desc = token.error_description.as_deref().unwrap_or("");
        anyhow::bail!("Session expired. Run 'aegis auth login' to authenticate. ({error}: {desc})");
    }

    let access_key = token
        .access_token
        .ok_or_else(|| anyhow::anyhow!("No access token in refresh response"))?;
    let refresh_key = token
        .refresh_token
        .ok_or_else(|| anyhow::anyhow!("No refresh token in refresh response"))?;
    let expires_in = token.expires_in.unwrap_or(900);
    let expires_at = Utc::now() + chrono::Duration::seconds(expires_in as i64);

    let scopes: Vec<String> = token
        .scope
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .map(String::from)
        .collect();
    let roles = super::device_flow::roles_of_access_token(&access_key);

    // Keycloak issues a new refresh token on every refresh; it is kept in
    // place of the old one.
    Ok(AegisProfile {
        access_key: access_key.into(),
        refresh_key: refresh_key.into(),
        expires_at,
        roles,
        scopes,
        ..profile.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    type Seen = std::sync::Arc<std::sync::Mutex<Option<(String, HashMap<String, String>)>>>;

    async fn token_endpoint(
        axum::extract::State(seen): axum::extract::State<Seen>,
        uri: axum::http::Uri,
        axum::Form(form): axum::Form<HashMap<String, String>>,
    ) -> axum::Json<serde_json::Value> {
        *seen.lock().unwrap() = Some((uri.path().to_string(), form));
        axum::Json(serde_json::json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh",
            "expires_in": 900,
        }))
    }

    /// The refresh grant reaches the auth server's token endpoint carrying the
    /// refresh token exactly as held.
    #[tokio::test]
    async fn refresh_sends_the_refresh_token_as_held() {
        let seen: Seen = Default::default();
        let app = axum::Router::new()
            .route(
                "/realms/aegis-system/protocol/openid-connect/token",
                axum::routing::post(token_endpoint),
            )
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let profile = AegisProfile {
            name: "default".to_string(),
            env: "dev.example.com".to_string(),
            realm: "aegis-system".to_string(),
            workspace: None,
            client_id: "aegis-cli".to_string(),
            access_key: "old-access".into(),
            refresh_key: "Mk7-refresh-grant-marker".into(),
            expires_at: Utc::now(),
            roles: vec![],
            scopes: vec![],
            login: Default::default(),
            chosen_profiles: Default::default(),
        };

        refresh_token_at(
            &format!("http://{addr}/realms/aegis-system/protocol/openid-connect"),
            &profile,
        )
        .await
        .expect("the refresh is granted");

        let (path, form) = seen.lock().unwrap().clone().expect("the grant arrived");
        assert_eq!(path, "/realms/aegis-system/protocol/openid-connect/token");
        assert_eq!(
            form.get("refresh_token").map(String::as_str),
            Some("Mk7-refresh-grant-marker"),
            "the refresh grant carried a different refresh token than the one held"
        );
    }

    fn consumer_profile() -> AegisProfile {
        AegisProfile {
            name: "myzaru.com".to_string(),
            env: "myzaru.com".to_string(),
            realm: "zaru-consumer".to_string(),
            workspace: Some("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d".to_string()),
            client_id: "aegis-cli".to_string(),
            access_key: "old-access".into(),
            refresh_key: "Mk7-consumer-refresh-marker".into(),
            expires_at: Utc::now(),
            roles: vec![],
            scopes: vec![],
            login: Default::default(),
            chosen_profiles: Default::default(),
        }
    }

    /// A refresh the auth server refuses, as it does once the refresh token
    /// has ended, tells the person to sign in again (ADR-093 SD4).
    #[tokio::test]
    async fn a_refused_refresh_says_to_sign_in_again() {
        async fn refused() -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
            (
                axum::http::StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({
                    "error": "invalid_grant",
                    "error_description": "Offline user session not found",
                })),
            )
        }
        let app = axum::Router::new().route("/token", axum::routing::post(refused));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let error = refresh_token_at(&format!("http://{addr}"), &consumer_profile())
            .await
            .expect_err("the refresh is refused")
            .to_string();
        assert!(error.contains("Run 'aegis auth login'"), "{error}");
        assert!(!error.contains("Mk7-consumer-refresh-marker"), "{error}");
    }

    /// A person's session refreshes on the realm it was signed in on, never
    /// the operator realm.
    #[test]
    fn a_persons_session_refreshes_on_the_consumer_realm() {
        assert_eq!(
            profile_oidc_base(&consumer_profile()).unwrap(),
            "https://auth.myzaru.com/realms/zaru-consumer/protocol/openid-connect"
        );
    }

    /// The refreshed session keeps its realm and its workspace, and the new
    /// refresh token in place of the old one.
    #[tokio::test]
    async fn a_refresh_keeps_the_realm_and_workspace_and_the_new_refresh_token() {
        let seen: Seen = Default::default();
        let app = axum::Router::new()
            .route(
                "/realms/zaru-consumer/protocol/openid-connect/token",
                axum::routing::post(token_endpoint),
            )
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let refreshed = refresh_token_at(
            &format!("http://{addr}/realms/zaru-consumer/protocol/openid-connect"),
            &consumer_profile(),
        )
        .await
        .expect("the refresh is granted");
        assert_eq!(refreshed.realm, "zaru-consumer");
        assert_eq!(
            refreshed.workspace.as_deref(),
            Some("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d")
        );
        assert_eq!(refreshed.refresh_key.expose(), "new-refresh");
    }
}
