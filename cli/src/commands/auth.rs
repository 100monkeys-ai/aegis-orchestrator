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
        #[arg(long, conflicts_with = "api_key")]
        operator: bool,
        /// Sign in with an `aegis_*` API key made in Zaru, under Settings,
        /// API keys, instead of the browser. The key is read from the
        /// AEGIS_API_KEY environment variable, else from stdin (prompted
        /// without echo at a terminal); never from the command line. The
        /// key's own profile governs every call.
        #[arg(long)]
        api_key: bool,
        /// What this sign-in is for, as Zaru lists it under Connected
        /// clients, where it can be revoked. Default: "aegis CLI on
        /// `<host>`, `<date>`".
        #[arg(long, conflicts_with = "api_key")]
        note: Option<String>,
    },
    /// Revoke the current session and clear local credentials.
    Logout,
    /// Show how commands sign in: with `AEGIS_KEY` when it is set, else
    /// with the active stored session.
    Status,
    /// Switch to a different stored session, by the name `aegis auth
    /// status` shows.
    Switch {
        /// The session to activate.
        session: String,
    },
    /// Print the current access key to stdout (for scripting).
    Token,
}

pub async fn handle_command(command: AuthCommand, output_format: OutputFormat) -> Result<()> {
    let notice = key_notice(&command, auth::env::aegis_key().as_deref());
    run_command(command, output_format).await?;
    if let Some(notice) = notice {
        eprintln!("{} {notice}", "!".yellow());
    }
    Ok(())
}

/// What a command that changes the stored session adds while `AEGIS_KEY` is
/// set: calls present that key and not the session (DEC-93 CLAUSE-805).
fn key_notice(command: &AuthCommand, aegis_key: Option<&str>) -> Option<&'static str> {
    let changes_session = matches!(
        command,
        AuthCommand::Login { .. } | AuthCommand::Logout | AuthCommand::Switch { .. }
    );
    (changes_session && aegis_key.is_some()).then_some(
        "AEGIS_KEY is set, so commands still use that key and not a stored session. Unset AEGIS_KEY to use the stored session.",
    )
}

async fn run_command(command: AuthCommand, output_format: OutputFormat) -> Result<()> {
    match command {
        AuthCommand::Login {
            env,
            non_interactive,
            operator,
            api_key,
            note,
        } => {
            let env = login_env(env, crate::auth::env::aegis_env());
            if api_key {
                login_with_api_key(&env).await
            } else {
                let note = session_note(
                    note.as_deref(),
                    &this_host(),
                    chrono::Utc::now().date_naive(),
                )?;
                login(
                    &env,
                    non_interactive,
                    auth::Realm::for_login(operator),
                    &note,
                )
                .await
            }
        }
        AuthCommand::Logout => logout().await,
        AuthCommand::Status => status(output_format).await,
        AuthCommand::Switch { session } => switch_profile(&session),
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

/// The longest note a sign-in may carry, in characters.
const NOTE_MAX_CHARS: usize = 128;

/// The note a browser sign-in is recorded with: `given`, trimmed, else
/// "aegis CLI on `<host>`, `<date>`". A blank note, or one longer than
/// [`NOTE_MAX_CHARS`], is refused.
pub(crate) fn session_note(
    given: Option<&str>,
    host: &str,
    today: chrono::NaiveDate,
) -> Result<String> {
    match given.map(str::trim) {
        None => Ok(format!("aegis CLI on {host}, {}", today.format("%Y-%m-%d"))),
        Some(note) if !note.is_empty() && note.chars().count() <= NOTE_MAX_CHARS => {
            Ok(note.to_string())
        }
        Some(_) => anyhow::bail!(
            "--note says what this sign-in is for: give it 1 to {NOTE_MAX_CHARS} characters, not only spaces."
        ),
    }
}

/// This machine's name, for the default note.
fn this_host() -> String {
    hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "this machine".to_string())
}

/// Record the session `access_token` was issued in with `note`, at the
/// API `api_base`, so Zaru lists it under Connected clients.
pub(crate) async fn record_session(api_base: &str, access_token: &str, note: &str) -> Result<()> {
    let response = reqwest::Client::new()
        .post(format!(
            "{}/v1/mcp-connections/cli-sessions",
            api_base.trim_end_matches('/')
        ))
        .bearer_auth(access_token)
        .json(&serde_json::json!({ "note": note }))
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("recording this sign-in answered {status}: {body}");
    }
    Ok(())
}

async fn login(env: &str, non_interactive: bool, realm: auth::Realm, note: &str) -> Result<()> {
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
    // The sign-in holds whether or not it is recorded; unrecorded, it is
    // not listed in Zaru, so say so.
    let (api_base, port) = auth::api_target_from(None, None, Some(env));
    let api_base = if port == 443 {
        api_base
    } else {
        format!("{api_base}:{port}")
    };
    if let Err(e) = record_session(&api_base, profile.access_key.expose(), note).await {
        eprintln!(
            "{} This sign-in could not be recorded, so Zaru does not list it under Connected clients: {e}",
            "!".yellow()
        );
    }

    keep_session(profile)?;

    println!(
        "{} Authenticated. Session: {} ({})",
        "✓".green(),
        profile_name.bold(),
        roles.cyan()
    );
    Ok(())
}

/// Store `session` as the active one. A profile chosen with `aegis profile
/// use` on the session it replaces is kept, so a new sign-in never drops
/// it and widens what the CLI's calls may reach.
fn keep_session(mut session: auth::AegisProfile) -> Result<()> {
    let mut store = auth::load_store().unwrap_or_default();
    if let Some(previous) = store.profiles.get(&session.name) {
        session.chosen_profiles = previous.chosen_profiles.clone();
    }
    let name = session.name.clone();
    store.profiles.insert(name.clone(), session);
    store.active_profile = name;
    auth::save_store(&store)
}

/// The environment variable `aegis auth login --api-key` reads the key from.
pub(crate) const API_KEY_ENV: &str = "AEGIS_API_KEY";

/// The API key to sign in with: `from_env` (AEGIS_API_KEY) when set and not
/// empty, else the first line of `stdin`. A value that is not an `aegis_*`
/// key is refused, and the refusal never shows it.
pub(crate) fn read_api_key(
    from_env: Option<String>,
    stdin: &mut dyn std::io::BufRead,
) -> Result<aegis_orchestrator_core::domain::secrets::SensitiveString> {
    let key = match from_env.filter(|v| !v.trim().is_empty()) {
        Some(key) => key.trim().to_string(),
        None => {
            let mut line = String::new();
            stdin.read_line(&mut line)?;
            line.trim().to_string()
        }
    };
    if key.is_empty() {
        anyhow::bail!("No API key was given: set {API_KEY_ENV}, or pipe the key to stdin.");
    }
    if !key.starts_with("aegis_") {
        anyhow::bail!(
            "That is not an AEGIS API key: a key starts with aegis_. Make one in Zaru, under Settings, API keys."
        );
    }
    Ok(key.into())
}

/// Read the API key: from AEGIS_API_KEY, else from stdin, prompted without
/// echo when stdin is a terminal.
fn api_key_from_caller() -> Result<aegis_orchestrator_core::domain::secrets::SensitiveString> {
    use std::io::IsTerminal;
    let from_env = std::env::var(API_KEY_ENV).ok();
    if from_env.as_deref().is_some_and(|v| !v.trim().is_empty()) || !std::io::stdin().is_terminal()
    {
        return read_api_key(from_env, &mut std::io::stdin().lock());
    }
    let typed = dialoguer::Password::new()
        .with_prompt("API key")
        .interact()?;
    read_api_key(None, &mut std::io::Cursor::new(typed.into_bytes()))
}

/// `aegis auth login --api-key`: check the key with the environment's API
/// and store it as the active session.
async fn login_with_api_key(env: &str) -> Result<()> {
    let key = api_key_from_caller()?;
    let (host, port) = auth::api_target_from(None, None, Some(env));
    // Read to present as the bearer of the check, which never shows it.
    let client = crate::daemon::DaemonClient::new(&host, port)?.with_auth(key.expose().to_string());
    let facts = crate::daemon::seal_client::validate_api_key(&client).await?;
    keep_session(auth::AegisProfile {
        name: env.to_string(),
        env: env.to_string(),
        realm: auth::Realm::Person.slug().to_string(),
        workspace: None,
        client_id: "aegis-cli".to_string(),
        access_key: key,
        refresh_key: String::new().into(),
        expires_at: chrono::Utc::now(),
        roles: vec![],
        scopes: vec![],
        login: auth::LoginKind::ApiKey,
        chosen_profiles: Default::default(),
    })?;
    println!(
        "{} Signed in to {} with an API key. The key's profile: {}.",
        "✓".green(),
        env.cyan(),
        facts
            .profile
            .map(|p| p.to_string())
            .unwrap_or_else(|| "none".to_string())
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

    if profile.login == auth::LoginKind::ApiKey {
        println!(
            "{} Logged out of {}. The API key itself is still valid until you revoke it in Zaru, under Settings, API keys.",
            "✓".green(),
            profile_name.cyan()
        );
        return Ok(());
    }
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
    from_aegis_key: bool,
    session: String,
    login: auth::LoginKind,
    profile: Option<auth::ChosenProfile>,
    env: String,
    realm: String,
    workspace: String,
    roles: Vec<String>,
    expires_at: String,
    scope_count: usize,
}

/// `AEGIS_KEY` as `aegis auth status` shows it, without the key.
#[derive(Serialize)]
struct KeyStatusOutput {
    from_aegis_key: bool,
    login: auth::LoginKind,
    workspace: String,
}

impl KeyStatusOutput {
    fn lines(&self) -> Vec<String> {
        vec![
            format!("{:14} AEGIS_KEY ({})", "Login:", self.login.label()),
            format!("{:14} {}", "Workspace:", self.workspace),
            "No stored session is used while AEGIS_KEY is set.".to_string(),
        ]
    }
}

/// What commands sign in with.
enum CurrentLogin {
    Key(KeyStatusOutput),
    Session(StatusOutput),
    None,
}

/// The active stored session; `None` when nobody is signed in.
fn stored_session() -> Result<Option<auth::AegisProfile>> {
    let mut store = auth::load_store()?;
    if store.active_profile.is_empty() {
        return Ok(None);
    }
    match store.profiles.remove(&store.active_profile) {
        Some(session) => Ok(Some(session)),
        None => anyhow::bail!(
            "Active profile '{}' not found in store.",
            store.active_profile
        ),
    }
}

/// `aegis_key` when it is set, and then `load` is not called: no stored
/// session is read (DEC-93 CLAUSE-805). Else the session `load` reads.
/// `workspace` is the one the CLI acts in.
fn current_login(
    aegis_key: Option<&str>,
    workspace: Option<String>,
    load: impl FnOnce() -> Result<Option<auth::AegisProfile>>,
) -> Result<CurrentLogin> {
    if let Some(key) = aegis_key {
        // An API key starts with `aegis_`; anything else is a device
        // session's access token, as `aegis auth token` prints it.
        // With no workspace named, an API key acts in the one it was made
        // for (ADR-093), which can be a team's.
        let (login, unnamed) = if key.starts_with("aegis_") {
            (auth::LoginKind::ApiKey, "the key's own")
        } else {
            (auth::LoginKind::Device, "personal")
        };
        return Ok(CurrentLogin::Key(KeyStatusOutput {
            from_aegis_key: true,
            login,
            workspace: workspace.unwrap_or_else(|| unnamed.to_string()),
        }));
    }
    let Some(profile) = load()? else {
        return Ok(CurrentLogin::None);
    };
    Ok(CurrentLogin::Session(StatusOutput {
        from_aegis_key: false,
        session: profile.name.clone(),
        login: profile.login,
        profile: auth::profile_in(&profile, workspace.as_deref()),
        env: profile.env.clone(),
        realm: profile.realm.clone(),
        workspace: profile
            .workspace
            .clone()
            .unwrap_or_else(|| "personal".to_string()),
        roles: profile.roles.clone(),
        expires_at: profile.expires_at.to_rfc3339(),
        scope_count: profile.scopes.len(),
    }))
}

async fn status(output_format: OutputFormat) -> Result<()> {
    let current = current_login(
        auth::env::aegis_key().as_deref(),
        auth::selected_workspace()?,
        stored_session,
    )?;
    let output = match current {
        CurrentLogin::Session(output) => output,
        CurrentLogin::Key(shown) if output_format.is_structured() => {
            return render_serialized(output_format, &shown);
        }
        CurrentLogin::Key(shown) => {
            for line in shown.lines() {
                println!("{line}");
            }
            return Ok(());
        }
        CurrentLogin::None => {
            println!("Not authenticated. Run 'aegis auth login'.");
            return Ok(());
        }
    };

    if output_format.is_structured() {
        return render_serialized(output_format, &output);
    }

    println!("{:14} {}", "Session:".dimmed(), output.session.bold());
    println!("{:14} {}", "Login:".dimmed(), output.login.label());
    println!(
        "{:14} {}",
        "Profile:".dimmed(),
        output
            .profile
            .as_ref()
            .map(auth::ChosenProfile::label)
            .unwrap_or_else(|| crate::commands::status::NO_PROFILE.to_string())
    );
    println!("{:14} {}", "Environment:".dimmed(), output.env.cyan());
    println!("{:14} {}", "Realm:".dimmed(), output.realm);
    println!("{:14} {}", "Workspace:".dimmed(), output.workspace);
    println!("{:14} {}", "Roles:".dimmed(), output.roles.join(", "));
    if output.login == auth::LoginKind::Device {
        println!("{:14} {}", "Expires:".dimmed(), output.expires_at);
    }
    println!("{:14} {}", "Scopes:".dimmed(), output.scope_count);
    Ok(())
}

fn switch_profile(profile_name: &str) -> Result<()> {
    let mut store = auth::load_store()?;
    if !store.profiles.contains_key(profile_name) {
        let available: Vec<&String> = store.profiles.keys().collect();
        anyhow::bail!(
            "Session '{}' not found. Available: {}",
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
        "{} Switched to session '{}'.",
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
            login: Default::default(),
            chosen_profiles: Default::default(),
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

    /// `aegis auth login --api-key` reads the key from `AEGIS_API_KEY`, else
    /// from stdin, never from the command line.
    #[test]
    fn the_api_key_is_read_from_the_environment_else_stdin() {
        let mut stdin = std::io::Cursor::new(b"aegis_Mk7-stdin-marker\n".to_vec());
        assert_eq!(
            read_api_key(Some("aegis_Mk7-env-marker".to_string()), &mut stdin)
                .unwrap()
                .expose(),
            "aegis_Mk7-env-marker"
        );
        let mut stdin = std::io::Cursor::new(b"  aegis_Mk7-stdin-marker \n".to_vec());
        assert_eq!(
            read_api_key(None, &mut stdin).unwrap().expose(),
            "aegis_Mk7-stdin-marker"
        );
        let mut stdin = std::io::Cursor::new(b"aegis_Mk7-stdin-marker\n".to_vec());
        assert_eq!(
            read_api_key(Some(String::new()), &mut stdin)
                .unwrap()
                .expose(),
            "aegis_Mk7-stdin-marker",
            "an empty AEGIS_API_KEY names no key"
        );
    }

    /// A value that is not an `aegis_*` key is refused, and the refusal never
    /// shows the value.
    #[test]
    fn a_value_that_is_not_a_key_is_refused_without_echoing_it() {
        let mut stdin = std::io::Cursor::new(b"Mk7-not-a-key-marker\n".to_vec());
        let err = read_api_key(None, &mut stdin).unwrap_err().to_string();
        assert!(!err.contains("Mk7-not-a-key-marker"), "{err}");
        assert!(err.contains("aegis_"), "{err}");
        let mut empty = std::io::Cursor::new(Vec::new());
        assert!(read_api_key(None, &mut empty).is_err());
    }

    /// `--api-key` takes no value on the command line.
    #[test]
    fn api_key_is_a_switch_not_a_value() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            command: AuthCommand,
        }
        let parsed = Cli::try_parse_from(["aegis", "login", "--api-key"]).unwrap();
        assert!(matches!(
            parsed.command,
            AuthCommand::Login { api_key: true, .. }
        ));
        assert!(Cli::try_parse_from(["aegis", "login", "--api-key", "aegis_x"]).is_err());
        assert!(Cli::try_parse_from(["aegis", "login", "--api-key=aegis_x"]).is_err());
    }

    const KEY: &str = "aegis_authstatuskeymarker0000000000";

    /// With `AEGIS_KEY` set, `aegis auth status` shows that key as the
    /// sign-in and opens no stored session (DEC-93 CLAUSE-805;
    /// aegis-architecture ITEM-194). The key itself is never shown.
    #[test]
    fn with_a_key_the_status_is_the_keys_and_no_store_is_opened() {
        for (key, kind, workspace) in [
            (KEY, "API key", "the key's own"),
            ("eyJ.access.token", "device session", "personal"),
        ] {
            let current = current_login(Some(key), None, || panic!("the store was opened"));
            let Ok(CurrentLogin::Key(shown)) = current else {
                panic!("not the key's status");
            };
            let lines = shown.lines().join("\n");
            assert!(lines.contains("AEGIS_KEY"), "{lines}");
            assert!(lines.contains(kind), "{lines}");
            assert!(lines.contains(workspace), "{lines}");
            assert!(!lines.contains(key), "the key is never shown");
            let json = serde_json::to_value(&shown).unwrap();
            assert_eq!(json["from_aegis_key"], true);
            assert_eq!(json["workspace"], workspace);
            assert!(!json.to_string().contains(key), "the key is never shown");
        }
    }

    /// Without a key the stored session is the sign-in, as before, and a
    /// store that cannot be opened is an error.
    #[test]
    fn without_a_key_the_status_is_the_stored_sessions() {
        let none = current_login(None, None, || Ok(None));
        assert!(matches!(none, Ok(CurrentLogin::None)));
        assert!(current_login(None, None, || anyhow::bail!("cannot be opened")).is_err());

        let session = auth::AegisProfile {
            name: "stored.example".to_string(),
            env: "stored.example".to_string(),
            realm: auth::Realm::Person.slug().to_string(),
            workspace: None,
            client_id: "aegis-cli".to_string(),
            access_key: KEY.to_string().into(),
            refresh_key: String::new().into(),
            expires_at: chrono::Utc::now(),
            roles: vec![],
            scopes: vec![],
            login: auth::LoginKind::ApiKey,
            chosen_profiles: Default::default(),
        };
        let Ok(CurrentLogin::Session(shown)) = current_login(None, None, || Ok(Some(session)))
        else {
            panic!("not the stored session's status");
        };
        assert_eq!(shown.session, "stored.example");
        assert!(!shown.from_aegis_key);
    }

    /// A command that changes the stored session says that calls keep using
    /// `AEGIS_KEY`, and only while it is set.
    #[test]
    fn a_change_of_the_stored_session_says_the_key_is_still_in_use() {
        let switch = AuthCommand::Switch {
            session: "myzaru.com".to_string(),
        };
        let login = AuthCommand::Login {
            env: None,
            non_interactive: false,
            operator: false,
            api_key: false,
            note: None,
        };
        for command in [&switch, &login, &AuthCommand::Logout] {
            let notice = key_notice(command, Some(KEY)).expect("a notice");
            assert!(notice.contains("AEGIS_KEY"), "{notice}");
            assert_eq!(key_notice(command, None), None);
        }
        for command in [&AuthCommand::Status, &AuthCommand::Token] {
            assert_eq!(key_notice(command, Some(KEY)), None);
        }
    }
}

#[cfg(test)]
#[path = "auth_note_tests.rs"]
mod auth_note_tests;
