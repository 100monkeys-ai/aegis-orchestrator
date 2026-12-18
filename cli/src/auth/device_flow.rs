// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use anyhow::{Context, Result};
use chrono::Utc;
use colored::Colorize;
use serde::Deserialize;

use super::profile::AegisProfile;
use super::realm::{oidc_base, Realm};

const CLIENT_ID: &str = "aegis-cli";

/// The scopes `aegis auth login` requests: the standard ones only. The
/// resource:action scopes the orchestrator checks are the client's default
/// scopes, granted without being requested, and a role is never requested
/// as a scope; roles are read from the token ([`roles_of_access_token`]).
pub(crate) const LOGIN_SCOPES: &str = "openid profile offline_access";

#[derive(Deserialize)]
struct DeviceAuthResponse {
    device_code: String,
    user_code: String,
    verification_uri_complete: String,
    expires_in: u64,
    interval: u64,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    scope: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// A PKCE verifier (RFC 7636): 64 characters of the unreserved set.
pub(crate) fn pkce_verifier() -> String {
    use rand::Rng;
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut rng = rand::rng();
    (0..64)
        .map(|_| CHARS[rng.random_range(0..CHARS.len())] as char)
        .collect()
}

/// The S256 challenge of `verifier`: base64url, unpadded, of its SHA-256.
pub(crate) fn pkce_challenge(verifier: &str) -> String {
    use base64::Engine;
    use sha2::Digest;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()))
}

/// The device authorization request's form: the public client, the
/// standard scopes, and the PKCE challenge of `verifier`.
pub(crate) fn device_authorization_form(verifier: &str) -> Vec<(&'static str, String)> {
    vec![
        ("client_id", CLIENT_ID.to_string()),
        ("scope", LOGIN_SCOPES.to_string()),
        ("code_challenge", pkce_challenge(verifier)),
        ("code_challenge_method", "S256".to_string()),
    ]
}

/// The roles an access token carries: its realm roles
/// (`realm_access.roles`) and, for an operator, its `aegis_role` claim. The
/// token is read, not verified: the orchestrator verifies it on every call;
/// these are only shown.
pub(crate) fn roles_of_access_token(token: &str) -> Vec<String> {
    use base64::Engine;
    let Some(payload) = token.split('.').nth(1) else {
        return Vec::new();
    };
    let Ok(bytes) =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('='))
    else {
        return Vec::new();
    };
    let Ok(claims) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Vec::new();
    };
    let mut roles: Vec<String> = claims
        .pointer("/realm_access/roles")
        .and_then(|r| r.as_array())
        .map(|r| {
            r.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    if let Some(role) = claims.get("aegis_role").and_then(|r| r.as_str()) {
        if !roles.iter().any(|r| r == role) {
            roles.push(role.to_string());
        }
    }
    roles
}

pub async fn run_device_flow(env: &str, realm: Realm) -> Result<AegisProfile> {
    let auth_base = oidc_base(&format!("https://auth.{env}"), realm);
    run_device_flow_at(&auth_base, env, realm).await
}

/// The device flow against the OpenID Connect endpoints under `auth_base`.
pub(crate) async fn run_device_flow_at(
    auth_base: &str,
    env: &str,
    realm: Realm,
) -> Result<AegisProfile> {
    let verifier = pkce_verifier();
    // Audit 002 §4.37.9 — bound the wait on a frozen IdP. Without an
    // explicit timeout, a dropped SYN or stalled TLS handshake hangs the
    // CLI indefinitely.
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("reqwest client must build");

    let device_resp = client
        .post(format!("{auth_base}/auth/device"))
        .form(&device_authorization_form(&verifier))
        .send()
        .await
        .context("Failed to connect to auth server. Check --env and network connectivity.")?;

    if !device_resp.status().is_success() {
        let status = device_resp.status();
        let body = device_resp.text().await.unwrap_or_default();
        anyhow::bail!("Auth server returned {status}: {body}");
    }

    let device_auth: DeviceAuthResponse = device_resp
        .json()
        .await
        .context("Failed to parse device auth response")?;

    println!();
    println!(
        "! First copy your one-time code: {}",
        device_auth.user_code.bold().yellow()
    );
    println!();
    println!(
        "  Open this URL in your browser:\n  {}",
        device_auth.verification_uri_complete.cyan().underline()
    );
    println!();
    println!("  Waiting for authentication...");

    let poll_interval = std::time::Duration::from_secs(device_auth.interval.max(5));
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(device_auth.expires_in);

    loop {
        tokio::time::sleep(poll_interval).await;

        if std::time::Instant::now() > deadline {
            anyhow::bail!("Authentication timed out. Run 'aegis auth login' to try again.");
        }

        let token_resp = client
            .post(format!("{auth_base}/token"))
            .form(&[
                ("client_id", CLIENT_ID),
                ("device_code", device_auth.device_code.as_str()),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("code_verifier", verifier.as_str()),
            ])
            .send()
            .await
            .context("Failed to poll token endpoint")?;

        let token: TokenResponse = token_resp
            .json()
            .await
            .context("Failed to parse token response")?;

        if let Some(ref error) = token.error {
            match error.as_str() {
                "authorization_pending" => continue,
                "slow_down" => {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                }
                "access_denied" => anyhow::bail!("Authentication was denied."),
                "expired_token" => {
                    anyhow::bail!("Device code expired. Run 'aegis auth login' to try again.")
                }
                other => {
                    let desc = token.error_description.as_deref().unwrap_or("");
                    anyhow::bail!("Authentication failed: {other} — {desc}");
                }
            }
        }

        let access_key = token
            .access_token
            .ok_or_else(|| anyhow::anyhow!("No access token in response"))?;
        let refresh_key = token
            .refresh_token
            .ok_or_else(|| anyhow::anyhow!("No refresh token in response"))?;
        let expires_in = token.expires_in.unwrap_or(900);
        let expires_at = Utc::now() + chrono::Duration::seconds(expires_in as i64);

        let scopes: Vec<String> = token
            .scope
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .map(String::from)
            .collect();
        let roles = roles_of_access_token(&access_key);

        return Ok(AegisProfile {
            name: realm.profile_name(env),
            env: env.to_string(),
            realm: realm.slug().to_string(),
            workspace: None,
            client_id: CLIENT_ID.to_string(),
            access_key: access_key.into(),
            refresh_key: refresh_key.into(),
            expires_at,
            roles,
            scopes,
            login: Default::default(),
            chosen_profiles: Default::default(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// RFC 7636 Appendix B's verifier and challenge.
    #[test]
    fn the_pkce_challenge_is_s256() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let verifier = pkce_verifier();
        assert_eq!(verifier.len(), 64);
        assert_ne!(
            verifier,
            pkce_verifier(),
            "two logins drew the same verifier"
        );
    }

    /// The login requests the standard scopes only, never a role
    /// (decision D2), and carries the PKCE challenge.
    #[test]
    fn the_login_requests_only_the_standard_scopes() {
        let form: HashMap<_, _> = device_authorization_form("v").into_iter().collect();
        assert_eq!(form["scope"], "openid profile offline_access");
        assert!(!form["scope"].contains("aegis:"));
        assert_eq!(form["client_id"], "aegis-cli");
        assert_eq!(form["code_challenge_method"], "S256");
        assert_eq!(form["code_challenge"], pkce_challenge("v"));
    }

    fn token_with(claims: serde_json::Value) -> String {
        let b64 = |v: &serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap())
        };
        format!(
            "{}.{}.sig",
            b64(&serde_json::json!({"alg": "RS256"})),
            b64(&claims)
        )
    }

    #[test]
    fn roles_are_read_from_the_token() {
        let token = token_with(serde_json::json!({
            "realm_access": {"roles": ["default-roles-aegis-system", "aegis:operator"]},
            "aegis_role": "aegis:operator",
        }));
        assert_eq!(
            roles_of_access_token(&token),
            vec![
                "default-roles-aegis-system".to_string(),
                "aegis:operator".to_string()
            ]
        );
        assert!(roles_of_access_token("not-a-token").is_empty());
    }

    type Seen = Arc<Mutex<Vec<(String, HashMap<String, String>)>>>;

    async fn device(
        axum::extract::State(seen): axum::extract::State<Seen>,
        uri: axum::http::Uri,
        axum::Form(form): axum::Form<HashMap<String, String>>,
    ) -> axum::Json<serde_json::Value> {
        seen.lock().unwrap().push((uri.path().to_string(), form));
        axum::Json(serde_json::json!({
            "device_code": "dev-code",
            "user_code": "ABCD-EFGH",
            "verification_uri_complete": "https://auth.example/device?user_code=ABCD-EFGH",
            "expires_in": 60,
            "interval": 1,
        }))
    }

    async fn token(
        axum::extract::State(seen): axum::extract::State<Seen>,
        uri: axum::http::Uri,
        axum::Form(form): axum::Form<HashMap<String, String>>,
    ) -> axum::Json<serde_json::Value> {
        seen.lock().unwrap().push((uri.path().to_string(), form));
        axum::Json(serde_json::json!({
            "access_token": "a.e30.s",
            "refresh_token": "refresh",
            "expires_in": 300,
            "scope": "openid profile",
        }))
    }

    /// A person's login runs on the consumer realm, proves the PKCE
    /// verifier at the token endpoint, and is stored as that realm's
    /// session (decisions D1, D3).
    #[tokio::test]
    async fn a_persons_login_runs_on_the_consumer_realm_with_pkce() {
        let seen: Seen = Default::default();
        let base = "/realms/zaru-consumer/protocol/openid-connect";
        let app = axum::Router::new()
            .route(&format!("{base}/auth/device"), axum::routing::post(device))
            .route(&format!("{base}/token"), axum::routing::post(token))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let profile =
            run_device_flow_at(&format!("http://{addr}{base}"), "myzaru.com", Realm::Person)
                .await
                .expect("signed in");

        assert_eq!(profile.realm, "zaru-consumer");
        assert_eq!(profile.name, "myzaru.com");
        assert_eq!(profile.workspace, None);
        let seen = seen.lock().unwrap();
        let (_, asked) = &seen[0];
        let (path, granted) = &seen[1];
        assert_eq!(path, &format!("{base}/token"));
        assert_eq!(
            pkce_challenge(&granted["code_verifier"]),
            asked["code_challenge"],
            "the token request did not prove the verifier of the challenge sent"
        );
    }
}
