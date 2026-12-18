// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Authentication commands for the AEGIS CLI
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements aegis auth login/logout/status/switch/token commands

use anyhow::Result;
use clap::Subcommand;
use colored::Colorize;
use serde::Serialize;

use crate::auth;
use crate::output::{render_serialized, OutputFormat};

#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Authenticate with an AEGIS environment using your browser: as a
    /// person (your own and your teams' workspaces), or with `--operator`
    /// as a platform operator.
    Login {
        /// Environment hostname (e.g. myzaru.com).
        /// Auth endpoint is derived as `https://auth.<hostname>`, API as `https://api.<hostname>`.
        /// Precedence: --env flag > AEGIS_ENV env var > "myzaru.com" default.
        #[arg(long)]
        env: Option<String>,
        /// Exit non-zero if not already authenticated (for CI/CD pipelines).
        #[arg(long)]
        non_interactive: bool,
        /// Sign in as a platform operator (the aegis-system realm) instead
        /// of as a person (the zaru-consumer realm).
        #[arg(long)]
        operator: bool,
    },
    /// Revoke the current session and clear local credentials.
    Logout,
    /// Show the current authentication status.
    Status,
    /// Switch to a different stored auth profile.
    Switch {
        /// Profile name to activate.
        profile: String,
    },
    /// Print the current access key to stdout (for scripting).
    Token,
}

pub async fn handle_command(command: AuthCommand, output_format: OutputFormat) -> Result<()> {
    match command {
        AuthCommand::Login {
            env,
            non_interactive,
            operator,
        } => {
            let env = login_env(env, crate::auth::env::aegis_env());
            login(&env, non_interactive, auth::Realm::for_login(operator)).await
        }
        AuthCommand::Logout => logout().await,
        AuthCommand::Status => status(output_format).await,
        AuthCommand::Switch { profile } => switch_profile(&profile),
        AuthCommand::Token => print_token().await,
    }
}

/// The environment a login signs in to when none is named: production.
pub(crate) const DEFAULT_ENV: &str = "myzaru.com";

/// The environment a login targets: `--env`, else `AEGIS_ENV`, else
/// [`DEFAULT_ENV`].
pub(crate) fn login_env(flag: Option<String>, aegis_env: Option<String>) -> String {
    flag.or(aegis_env)
        .unwrap_or_else(|| DEFAULT_ENV.to_string())
}

async fn login(env: &str, non_interactive: bool, realm: auth::Realm) -> Result<()> {
    if non_interactive {
        match auth::require_key().await {
            Ok(_) => {
                println!("{} Already authenticated.", "✓".green());
                return Ok(());
            }
            Err(e) => anyhow::bail!("{e}"),
        }
    }

    println!(
        "{} Authenticating with {} ({})...",
        "»".dimmed(),
        env.cyan(),
        realm.slug()
    );
    let profile = auth::run_device_flow(env, realm).await?;
    let profile_name = profile.name.clone();
    let roles = profile.roles.join(", ");

    let mut store = auth::load_store().unwrap_or_default();
    store.profiles.insert(profile_name.clone(), profile);
    store.active_profile = profile_name.clone();
    auth::save_store(&store)?;

    println!(
        "{} Authenticated. Profile: {} ({})",
        "✓".green(),
        profile_name.bold(),
        roles.cyan()
    );
    Ok(())
}

async fn logout() -> Result<()> {
    let mut store = auth::load_store()?;
    let profile_name = store.active_profile.clone();

    if profile_name.is_empty() || !store.profiles.contains_key(&profile_name) {
        println!("Not currently authenticated.");
        return Ok(());
    }

    let profile = store.profiles.remove(&profile_name).unwrap();
    store.active_profile = store.profiles.keys().next().cloned().unwrap_or_default();
    auth::save_store(&store)?;

    // Best-effort revocation
    let _ = revoke_session(&profile).await;

    println!("{} Logged out of {}.", "✓".green(), profile_name.cyan());
    Ok(())
}

async fn revoke_session(profile: &auth::AegisProfile) -> Result<()> {
    // The session is ended on the realm it was signed in on.
    let url = format!(
        "{}/logout",
        auth::realm::oidc_base(
            &format!("https://auth.{}", profile.env),
            auth::Realm::from_slug(&profile.realm)?,
        )
    );
    revoke_session_at(&url, profile).await
}

/// Revoke the session at the OpenID Connect logout endpoint `url`.
async fn revoke_session_at(url: &str, profile: &auth::AegisProfile) -> Result<()> {
    // Audit 002 §4.37.9 — bound the logout wait on a frozen IdP. Logout is
    // best-effort, so use a tight budget to avoid hanging the user's
    // terminal on a flaky auth host.
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| anyhow::anyhow!("reqwest client build: {e}"))?;
    client
        .post(url)
        .form(&[
            ("client_id", "aegis-cli"),
            // Read to send with the logout, which revokes it.
            ("refresh_token", profile.refresh_key.expose()),
        ])
        .send()
        .await?;
    Ok(())
}

#[derive(Serialize)]
struct StatusOutput {
    profile: String,
    env: String,
    realm: String,
    workspace: String,
    roles: Vec<String>,
    expires_at: String,
    scope_count: usize,
}

async fn status(output_format: OutputFormat) -> Result<()> {
    let store = auth::load_store()?;

    if store.active_profile.is_empty() {
        println!("Not authenticated. Run 'aegis auth login'.");
        return Ok(());
    }

    let profile = store.profiles.get(&store.active_profile).ok_or_else(|| {
        anyhow::anyhow!(
            "Active profile '{}' not found in store.",
            store.active_profile
        )
    })?;

    let output = StatusOutput {
        profile: profile.name.clone(),
        env: profile.env.clone(),
        realm: profile.realm.clone(),
        workspace: profile
            .workspace
            .clone()
            .unwrap_or_else(|| "personal".to_string()),
        roles: profile.roles.clone(),
        expires_at: profile.expires_at.to_rfc3339(),
        scope_count: profile.scopes.len(),
    };

    if output_format.is_structured() {
        return render_serialized(output_format, &output);
    }

    println!("{:14} {}", "Profile:".dimmed(), output.profile.bold());
    println!("{:14} {}", "Environment:".dimmed(), output.env.cyan());
    println!("{:14} {}", "Realm:".dimmed(), output.realm);
    println!("{:14} {}", "Workspace:".dimmed(), output.workspace);
    println!("{:14} {}", "Roles:".dimmed(), output.roles.join(", "));
    println!("{:14} {}", "Expires:".dimmed(), output.expires_at);
    println!("{:14} {}", "Scopes:".dimmed(), output.scope_count);
    Ok(())
}

fn switch_profile(profile_name: &str) -> Result<()> {
    let mut store = auth::load_store()?;
    if !store.profiles.contains_key(profile_name) {
        let available: Vec<&String> = store.profiles.keys().collect();
        anyhow::bail!(
            "Profile '{}' not found. Available: {}",
            profile_name,
            available
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    store.active_profile = profile_name.to_string();
    auth::save_store(&store)?;
    println!(
        "{} Switched to profile '{}'.",
        "✓".green(),
        profile_name.cyan()
    );
    Ok(())
}

async fn print_token() -> Result<()> {
    let key = auth::require_key().await?;
    println!("{key}");
    Ok(())
}

#[cfg(test)]
mod logout_tests {
    use super::*;
    use std::collections::HashMap;

    type Seen = std::sync::Arc<std::sync::Mutex<Option<(String, HashMap<String, String>)>>>;

    async fn logout_endpoint(
        axum::extract::State(seen): axum::extract::State<Seen>,
        uri: axum::http::Uri,
        axum::Form(form): axum::Form<HashMap<String, String>>,
    ) -> axum::http::StatusCode {
        *seen.lock().unwrap() = Some((uri.path().to_string(), form));
        axum::http::StatusCode::NO_CONTENT
    }

    /// Logout reaches the auth server's logout endpoint carrying the refresh
    /// token exactly as held, so the server can revoke it.
    #[tokio::test]
    async fn logout_sends_the_refresh_token_as_held() {
        let seen: Seen = Default::default();
        let app = axum::Router::new()
            .route(
                "/realms/aegis-system/protocol/openid-connect/logout",
                axum::routing::post(logout_endpoint),
            )
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let profile = auth::AegisProfile {
            name: "default".to_string(),
            env: "dev.example.com".to_string(),
            realm: "aegis-system".to_string(),
            workspace: None,
            client_id: "aegis-cli".to_string(),
            access_key: "access".into(),
            refresh_key: "Mk7-logout-refresh-marker".into(),
            expires_at: chrono::Utc::now(),
            roles: vec![],
            scopes: vec![],
        };

        revoke_session_at(
            &format!("http://{addr}/realms/aegis-system/protocol/openid-connect/logout"),
            &profile,
        )
        .await
        .expect("the logout is accepted");

        let (path, form) = seen.lock().unwrap().clone().expect("the logout arrived");
        assert_eq!(path, "/realms/aegis-system/protocol/openid-connect/logout");
        assert_eq!(
            form.get("refresh_token").map(String::as_str),
            Some("Mk7-logout-refresh-marker"),
            "logout carried a different refresh token than the one held"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With no `--env` and no `AEGIS_ENV`, a login signs in to production,
    /// `myzaru.com` (`https://auth.myzaru.com`, `https://api.myzaru.com`);
    /// the former default, `dev.100monkeys.ai`, no longer resolves.
    #[test]
    fn with_no_env_named_a_login_targets_production() {
        assert_eq!(login_env(None, None), "myzaru.com");
    }

    #[test]
    fn the_flag_wins_over_aegis_env_which_wins_over_the_default() {
        assert_eq!(
            login_env(Some("staging.example".into()), Some("other.example".into())),
            "staging.example"
        );
        assert_eq!(
            login_env(None, Some("other.example".into())),
            "other.example"
        );
    }
}
