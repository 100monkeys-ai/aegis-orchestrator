// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
mod device_flow;
pub(crate) mod env;
mod profile;
pub mod realm;
mod refresh;

pub use profile::{load_store, save_store, AegisProfile};
pub use realm::Realm;

/// The local daemon's address, which a command reaches when it names no
/// host and no session is signed in.
pub const LOCAL_HOST: &str = "127.0.0.1";
pub const LOCAL_PORT: u16 = 8088;

/// The API a command calls: the host (and port) it names with `--host`,
/// `--port` or `AEGIS_HOST`/`AEGIS_PORT`; else the signed-in environment's
/// API, `https://api.<env>` on 443; else the local daemon. Pure, for
/// [`api_target`].
pub(crate) fn api_target_from(
    explicit_host: Option<&str>,
    explicit_port: Option<u16>,
    signed_in_env: Option<&str>,
) -> (String, u16) {
    match (explicit_host, signed_in_env) {
        (Some(host), _) => (host.to_string(), explicit_port.unwrap_or(LOCAL_PORT)),
        (None, Some(env)) => (format!("https://api.{env}"), explicit_port.unwrap_or(443)),
        (None, None) => (LOCAL_HOST.to_string(), explicit_port.unwrap_or(LOCAL_PORT)),
    }
}

/// The active stored session, if one is signed in.
pub fn active_profile() -> Result<Option<AegisProfile>> {
    let store = load_store()?;
    Ok(store.profiles.get(&store.active_profile).cloned())
}

/// `api_target_from` with the active session's environment.
pub fn api_target(explicit_host: Option<&str>, explicit_port: Option<u16>) -> (String, u16) {
    let env = active_profile().ok().flatten().map(|p| p.env);
    api_target_from(explicit_host, explicit_port, env.as_deref())
}

/// The workspace named for this invocation by `--workspace` (whose clap
/// argument also reads `AEGIS_WORKSPACE`), set once by `main`.
static WORKSPACE_FLAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Record the workspace `--workspace` named; called once by `main`.
pub fn set_workspace_flag(named: String) {
    let _ = WORKSPACE_FLAG.set(named);
}

/// Whether `value` is a team's tenant id, `t-<uuid>`, as `aegis workspace
/// list` shows it.
fn is_team_tenant_id(value: &str) -> bool {
    value
        .strip_prefix("t-")
        .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
}

/// The workspace to act in: `named` (from `--workspace` or
/// `AEGIS_WORKSPACE`) when given, else the session's `stored` choice.
/// `personal` is the person's own workspace (`None`); anything else named
/// must be a team's tenant id, and is refused here otherwise rather than
/// sent as `X-Tenant-Id`. Pure, for [`selected_workspace`].
pub(crate) fn workspace_choice(
    named: Option<&str>,
    stored: Option<String>,
) -> Result<Option<String>> {
    match named.filter(|v| !v.is_empty()) {
        None => Ok(stored),
        Some("personal") => Ok(None),
        Some(id) if is_team_tenant_id(id) => Ok(Some(id.to_string())),
        Some(other) => anyhow::bail!(
            "--workspace (or AEGIS_WORKSPACE) takes `personal` or a team's tenant id (t-...), as `aegis workspace list` shows it; `{other}` is neither."
        ),
    }
}

/// The workspace the CLI acts in: the one `--workspace` or
/// `AEGIS_WORKSPACE` names for this invocation (`personal`, or a team's
/// tenant id), else the active session's choice (`aegis workspace use`);
/// `None` is the person's own workspace.
pub fn selected_workspace() -> Result<Option<String>> {
    let named = WORKSPACE_FLAG
        .get()
        .cloned()
        .or_else(|| std::env::var("AEGIS_WORKSPACE").ok());
    if named.as_deref().is_some_and(|v| !v.is_empty()) {
        return workspace_choice(named.as_deref(), None);
    }
    workspace_choice(None, active_profile()?.and_then(|p| p.workspace))
}

/// The workspace this invocation names explicitly, with `--workspace` or
/// `AEGIS_WORKSPACE`: commands that change a workspace's hosts never fall
/// back to the stored choice, so they act only where the person said.
pub fn explicit_workspace(what: &str) -> Result<Option<String>> {
    let named = WORKSPACE_FLAG
        .get()
        .cloned()
        .or_else(|| std::env::var("AEGIS_WORKSPACE").ok());
    explicit_workspace_from(named.as_deref(), what)
}

pub(crate) fn explicit_workspace_from(named: Option<&str>, what: &str) -> Result<Option<String>> {
    match named.filter(|v| !v.is_empty()) {
        None => anyhow::bail!(
            "{what} changes a workspace's hosts: name the workspace with --workspace (`personal`, or a team's tenant id t-...)."
        ),
        some => workspace_choice(some, None),
    }
}

/// Store `workspace` as the active session's choice.
pub fn set_workspace(workspace: Option<String>) -> Result<()> {
    let mut store = load_store()?;
    let name = store.active_profile.clone();
    let profile = store
        .profiles
        .get_mut(&name)
        .ok_or_else(|| anyhow::anyhow!("Not authenticated. Run 'aegis auth login'."))?;
    profile.workspace = workspace;
    save_store(&store)
}

/// A client of the API at `host`:`port`, presenting the session's key and,
/// in a team workspace, its tenant as `X-Tenant-Id`.
pub async fn api_client(host: &str, port: u16) -> Result<crate::daemon::DaemonClient> {
    let key = require_key().await?;
    Ok(crate::daemon::DaemonClient::new(host, port)?
        .with_auth(key)
        .with_tenant(selected_workspace()?))
}

use anyhow::Result;

/// Returns the bearer key for the current invocation.
///
/// Precedence:
/// 1. `AEGIS_KEY` env var — returned directly (CI/CD path)
/// 2. Active profile in `~/.aegis/auth.json`:
///    a. Access key still valid → return it
///    b. Access key expired, refresh key valid → silently refresh, persist, return new key
///    c. Refresh key expired → error prompting `aegis auth login`
/// 3. No profile → error prompting `aegis auth login`
pub async fn require_key() -> Result<String> {
    if let Some(key) = env::aegis_key() {
        return Ok(key);
    }

    let mut store = load_store()?;
    let profile_name = store.active_profile.clone();
    let profile = store
        .profiles
        .get(&profile_name)
        .ok_or_else(|| anyhow::anyhow!("Not authenticated. Run 'aegis auth login'."))?
        .clone();

    // Read here: the key is handed to the caller, which presents it as a
    // bearer token (or, for `aegis auth token`, prints it on request).
    if chrono::Utc::now() < profile.expires_at {
        return Ok(profile.access_key.expose().to_string());
    }

    // Silent refresh
    let refreshed = refresh::refresh_token(&profile).await?;
    store.profiles.insert(profile_name, refreshed.clone());
    save_store(&store)?;
    Ok(refreshed.access_key.expose_owned())
}

pub use device_flow::run_device_flow;

#[cfg(test)]
mod tests {
    use super::*;

    /// After a login every command calls the signed-in environment's API,
    /// not the local daemon (decision D4).
    #[test]
    fn a_signed_in_session_targets_its_environments_api() {
        assert_eq!(
            api_target_from(None, None, Some("myzaru.com")),
            ("https://api.myzaru.com".to_string(), 443)
        );
    }

    #[test]
    fn a_named_host_wins_over_the_session() {
        assert_eq!(
            api_target_from(Some("http://10.0.0.5"), Some(9000), Some("myzaru.com")),
            ("http://10.0.0.5".to_string(), 9000)
        );
    }

    const TEAM: &str = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";

    /// `--workspace` (or `AEGIS_WORKSPACE`) chooses the workspace for one
    /// invocation, over the session's stored choice.
    #[test]
    fn a_named_team_workspace_wins_over_the_stored_choice() {
        assert_eq!(
            workspace_choice(Some(TEAM), None).unwrap(),
            Some(TEAM.to_string())
        );
        assert_eq!(
            workspace_choice(
                Some(TEAM),
                Some("t-00000000-0000-4000-8000-000000000000".into())
            )
            .unwrap(),
            Some(TEAM.to_string())
        );
    }

    #[test]
    fn personal_names_the_persons_own_workspace_over_a_stored_team() {
        assert_eq!(
            workspace_choice(Some("personal"), Some(TEAM.into())).unwrap(),
            None
        );
    }

    #[test]
    fn with_no_workspace_named_the_stored_choice_stands() {
        assert_eq!(
            workspace_choice(None, Some(TEAM.into())).unwrap(),
            Some(TEAM.to_string())
        );
        assert_eq!(workspace_choice(Some(""), None).unwrap(), None);
    }

    /// A value that is neither `personal` nor a team's tenant id is refused
    /// here, rather than sent as `X-Tenant-Id` for the server to refuse.
    #[test]
    fn anything_but_personal_or_a_tenant_id_is_refused_with_the_forms_it_takes() {
        for bad in [
            "AEGIS Infrastructure",
            "aegis-infrastructure",
            "t-nope",
            "u-123",
        ] {
            let err = workspace_choice(Some(bad), None).unwrap_err().to_string();
            assert!(err.contains("personal"), "{err}");
            assert!(err.contains("aegis workspace list"), "{err}");
        }
    }

    #[test]
    fn with_no_session_and_no_host_the_local_daemon() {
        assert_eq!(
            api_target_from(None, None, None),
            (LOCAL_HOST.to_string(), LOCAL_PORT)
        );
    }
}
