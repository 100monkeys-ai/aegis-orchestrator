// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
mod device_flow;
pub(crate) mod env;
mod profile;
pub mod realm;
mod refresh;

pub use profile::{load_store, save_store, AegisProfile, ChosenProfile, LoginKind};
pub use realm::Realm;

/// The local daemon's address, which a command reaches when it names no
/// host and no session is signed in.
pub const LOCAL_HOST: &str = "127.0.0.1";
pub const LOCAL_PORT: u16 = 8088;

/// The API a command calls: the host (and port) it names with `--host`,
/// `--port` or `AEGIS_HOST`/`AEGIS_PORT`; else the API of the environment
/// [`target_env`] answers, `https://api.<env>` on 443; else the local
/// daemon. Pure, for [`api_target`].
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

/// The stored session a request is built from: the active one, and none
/// with `AEGIS_KEY` set, when the key is the credential and
/// `~/.aegis/auth.json` is not opened (DEC-93 CLAUSE-805;
/// aegis-architecture ITEM-194).
fn request_session() -> Result<Option<AegisProfile>> {
    if env::aegis_key().is_some() {
        return Ok(None);
    }
    active_profile()
}

/// The environment whose API a command calls when it names no host: with
/// `AEGIS_KEY` set (`key_set`) the one `AEGIS_ENV` names, and `stored` is
/// not asked; else the signed-in session's, which `stored` reads. Pure, for
/// [`api_target`].
pub(crate) fn target_env(
    key_set: bool,
    aegis_env: Option<String>,
    stored: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if key_set {
        aegis_env
    } else {
        stored()
    }
}

/// `api_target_from` with the environment `target_env` answers.
pub fn api_target(explicit_host: Option<&str>, explicit_port: Option<u16>) -> (String, u16) {
    let environment = target_env(env::aegis_key().is_some(), env::aegis_env(), || {
        active_profile().ok().flatten().map(|p| p.env)
    });
    api_target_from(explicit_host, explicit_port, environment.as_deref())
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
/// `None` is the person's own workspace. With `AEGIS_KEY` set no stored
/// session is read (DEC-93 CLAUSE-805; aegis-architecture ITEM-194), so
/// only a named workspace counts.
pub fn selected_workspace() -> Result<Option<String>> {
    let named = named_workspace();
    if named.as_deref().is_some_and(|v| !v.is_empty()) {
        return workspace_choice(named.as_deref(), None);
    }
    if env::aegis_key().is_some() {
        return Ok(None);
    }
    workspace_choice(None, active_profile()?.and_then(|p| p.workspace))
}

/// The workspace this invocation names explicitly, with `--workspace` or
/// `AEGIS_WORKSPACE`: commands that change a workspace's hosts never fall
/// back to the stored choice, so they act only where the person said.
pub fn explicit_workspace(what: &str) -> Result<Option<String>> {
    explicit_workspace_from(named_workspace().as_deref(), what)
}

/// The workspace `--workspace` or `AEGIS_WORKSPACE` names for this
/// invocation, as given; `None` when neither names one.
pub fn named_workspace() -> Option<String> {
    WORKSPACE_FLAG
        .get()
        .cloned()
        .or_else(|| std::env::var("AEGIS_WORKSPACE").ok())
}

pub(crate) fn explicit_workspace_from(named: Option<&str>, what: &str) -> Result<Option<String>> {
    named_or_refused(named, || {
        format!(
            "{what} changes a workspace's hosts: name the workspace with --workspace (`personal`, or a team's tenant id t-...)."
        )
    })
}

/// The workspace `named` explicitly, or `refusal` when none is: for a
/// command that acts only where the person said, never on the stored
/// choice.
pub(crate) fn named_or_refused(
    named: Option<&str>,
    refusal: impl FnOnce() -> String,
) -> Result<Option<String>> {
    match named.filter(|v| !v.is_empty()) {
        None => anyhow::bail!(refusal()),
        some => workspace_choice(some, None),
    }
}

/// Refuses `command`, which keeps a choice in the stored session, while
/// `AEGIS_KEY` is set: calls then present that key and read no stored
/// session (DEC-93 CLAUSE-805), so the choice would not apply to them.
pub(crate) fn needs_stored_session(command: &str) -> Result<()> {
    if env::aegis_key().is_some() {
        anyhow::bail!(
            "AEGIS_KEY is set, so commands use that key and not the stored session that `{command}` changes. Unset AEGIS_KEY first."
        );
    }
    Ok(())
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
/// in a team workspace, its tenant as `X-Tenant-Id`. With `AEGIS_KEY` set no
/// stored session is opened, for its login kind or anything else (DEC-93
/// CLAUSE-805; aegis-architecture ITEM-194): the key is the credential.
pub async fn api_client(host: &str, port: u16) -> Result<crate::daemon::DaemonClient> {
    if env::aegis_key().is_none() {
        if let Some(refusal) = active_profile()?.and_then(|p| rest_refusal(p.login)) {
            anyhow::bail!(refusal);
        }
    }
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

    if let Some(key) = stored_key(&profile, chrono::Utc::now()) {
        return Ok(key);
    }

    // Silent refresh
    let refreshed = refresh::refresh_token(&profile).await?;
    store.profiles.insert(profile_name, refreshed.clone());
    save_store(&store)?;
    Ok(refreshed.access_key.expose_owned())
}

/// The key a session presents as stored: an API key always (it is never
/// refreshed), a device session's access token while it is valid; `None`
/// when the access token has expired and must be refreshed.
pub(crate) fn stored_key(
    session: &AegisProfile,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<String> {
    // Read here: the key is handed to the caller, which presents it as a
    // bearer token (or, for `aegis auth token`, prints it on request).
    (session.login == LoginKind::ApiKey || now < session.expires_at)
        .then(|| session.access_key.expose().to_string())
}

/// Why a command on the REST API cannot run on a session signed in with
/// `login`: the REST API takes a person's device session only, so an API
/// key reaches the commands that call tools over SEAL and no other.
pub(crate) fn rest_refusal(login: LoginKind) -> Option<&'static str> {
    match login {
        LoginKind::Device => None,
        LoginKind::ApiKey => Some(
            "This command uses the REST API, which takes a device session; an API-key session runs the commands that call tools (secret, host-state, provider-state, seal, and the edge commands that call tools). Run 'aegis auth login' to sign in with your browser.",
        ),
    }
}

/// A profile as `GET /v1/profiles` lists it.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ListedProfile {
    pub id: uuid::Uuid,
    pub name: String,
}

/// The profile `named` names among `profiles`, by its name or its id. A
/// name that is none of them is refused with the names there are.
pub(crate) fn resolve_profile(named: &str, profiles: &[ListedProfile]) -> Result<ChosenProfile> {
    let by_id = uuid::Uuid::parse_str(named).ok();
    profiles
        .iter()
        .find(|p| Some(p.id) == by_id || p.name == named)
        .map(|p| ChosenProfile {
            id: p.id,
            name: Some(p.name.clone()),
        })
        .ok_or_else(|| {
            let names: Vec<&str> = profiles.iter().map(|p| p.name.as_str()).collect();
            if names.is_empty() {
                anyhow::anyhow!(
                    "{named:?} is not one of your profiles: this workspace has none. Make one in Zaru, under Settings, Profiles."
                )
            } else {
                anyhow::anyhow!(
                    "{named:?} is not one of your profiles: {}.",
                    names.join(", ")
                )
            }
        })
}

/// The key a workspace's chosen profile is stored under: the team's tenant
/// id, or `personal` for the person's own workspace.
fn workspace_key(workspace: Option<&str>) -> String {
    workspace.unwrap_or("personal").to_string()
}

/// The profile chosen in `workspace` (`None` is the person's own), and only
/// that workspace's: a workspace with no choice names none.
pub(crate) fn profile_in(session: &AegisProfile, workspace: Option<&str>) -> Option<ChosenProfile> {
    session
        .chosen_profiles
        .get(&workspace_key(workspace))
        .cloned()
}

/// Choose `profile` in `workspace`; `None` clears that workspace's choice
/// and no other.
pub(crate) fn set_profile_in(
    session: &mut AegisProfile,
    workspace: Option<&str>,
    profile: Option<ChosenProfile>,
) {
    let key = workspace_key(workspace);
    match profile {
        Some(profile) => {
            session.chosen_profiles.insert(key, profile);
        }
        None => {
            session.chosen_profiles.remove(&key);
        }
    }
}

/// The one line shown on switching to a workspace, `label` as a sentence
/// reads it, with no profile chosen.
pub(crate) fn no_profile_notice(label: &str) -> String {
    format!(
        "No profile chosen for {label}; the account's defaults apply. Choose one with `aegis profile use`."
    )
}

/// What switching to `workspace` says about its profile: the notice when
/// none is chosen there, else nothing.
pub(crate) fn switch_notice(
    session: &AegisProfile,
    workspace: Option<&str>,
    label: &str,
) -> Option<String> {
    profile_in(session, workspace)
        .is_none()
        .then(|| no_profile_notice(label))
}

/// The profile the active session's calls in `workspace` name; none with
/// `AEGIS_KEY` set, when no stored session is read and the key's own
/// profile applies.
pub fn profile_for(workspace: Option<&str>) -> Result<Option<ChosenProfile>> {
    Ok(request_session()?.and_then(|p| profile_in(&p, workspace)))
}

/// The profile the active session's calls name in the workspace it acts
/// in, chosen there with `aegis profile use`.
pub fn selected_profile() -> Result<Option<ChosenProfile>> {
    profile_for(selected_workspace()?.as_deref())
}

/// Store `profile` as the choice of the workspace the CLI acts in; `None`
/// clears that workspace's choice only.
pub fn set_profile(profile: Option<ChosenProfile>) -> Result<()> {
    let workspace = selected_workspace()?;
    let mut store = load_store()?;
    let name = store.active_profile.clone();
    let session = store
        .profiles
        .get_mut(&name)
        .ok_or_else(|| anyhow::anyhow!("Not authenticated. Run 'aegis auth login'."))?;
    set_profile_in(session, workspace.as_deref(), profile);
    save_store(&store)
}

/// The Zaru web origin of the active session's environment, where a
/// refusal's page is: `https://ask.<env>`; none with `AEGIS_KEY` set, when
/// no stored session is read.
pub fn web_origin() -> Option<String> {
    request_session()
        .ok()
        .flatten()
        .map(|p| format!("https://ask.{}", p.env))
}

pub use device_flow::run_device_flow;

/// Held by each test that sets `HOME`, which every test of the process
/// shares.
#[cfg(test)]
pub(crate) static HOME_OF_A_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

    const TEAM: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";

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

    /// With `AEGIS_KEY` set the environment whose API is called is the one
    /// `AEGIS_ENV` names, and no stored session is read for it; without the
    /// key it is the signed-in session's.
    #[test]
    fn with_a_key_the_environment_is_the_one_aegis_env_names() {
        fn not_read() -> Option<String> {
            panic!("a stored session was read with AEGIS_KEY set")
        }
        assert_eq!(
            target_env(true, Some("named.example".to_string()), not_read),
            Some("named.example".to_string())
        );
        assert_eq!(target_env(true, None, not_read), None);
        assert_eq!(
            target_env(false, None, || Some("stored.example".to_string())),
            Some("stored.example".to_string())
        );
    }

    fn session(login: LoginKind, expires_at: chrono::DateTime<chrono::Utc>) -> AegisProfile {
        AegisProfile {
            name: "myzaru.com".to_string(),
            env: "myzaru.com".to_string(),
            realm: "zaru-consumer".to_string(),
            workspace: None,
            client_id: "aegis-cli".to_string(),
            access_key: "aegis_Mk7-key-marker".into(),
            refresh_key: "".into(),
            expires_at,
            roles: vec![],
            scopes: vec![],
            login,
            chosen_profiles: Default::default(),
        }
    }

    const OTHER_TEAM: &str = "t-00000000-0000-4000-8000-000000000000";

    fn chosen(id: &str, name: &str) -> ChosenProfile {
        ChosenProfile {
            id: uuid::Uuid::parse_str(id).unwrap(),
            name: Some(name.to_string()),
        }
    }

    /// The profile chosen in one workspace is kept beside another's: each
    /// workspace names its own, and switching keeps each tenant's choice.
    #[test]
    fn each_workspace_keeps_its_own_profile() {
        let mut s = session(LoginKind::Device, chrono::Utc::now());
        let fundraising = chosen("5b0c1d2e-3f40-4152-8364-758697a8b9ca", "Fundraising");
        let monkeys = chosen("07993000-0000-4000-8000-000000000000", "100monkeys");
        set_profile_in(&mut s, None, Some(fundraising.clone()));
        set_profile_in(&mut s, Some(TEAM), Some(monkeys.clone()));
        assert_eq!(profile_in(&s, None), Some(fundraising.clone()));
        assert_eq!(profile_in(&s, Some(TEAM)), Some(monkeys.clone()));
        // Switching away and back keeps each choice.
        s.workspace = Some(TEAM.to_string());
        assert_eq!(profile_in(&s, s.workspace.as_deref()), Some(monkeys));
        s.workspace = None;
        assert_eq!(
            profile_in(&s, s.workspace.as_deref()),
            Some(fundraising.clone())
        );
        // Clearing one workspace's choice leaves the other's.
        set_profile_in(&mut s, Some(TEAM), None);
        assert_eq!(profile_in(&s, Some(TEAM)), None);
        assert_eq!(profile_in(&s, None), Some(fundraising));
    }

    /// A workspace with no choice of its own names no profile, whatever
    /// another tenant chose: no call ever names another tenant's profile.
    #[test]
    fn a_workspace_never_names_another_tenants_profile() {
        let mut s = session(LoginKind::Device, chrono::Utc::now());
        set_profile_in(
            &mut s,
            Some(TEAM),
            Some(chosen("07993000-0000-4000-8000-000000000000", "100monkeys")),
        );
        assert_eq!(profile_in(&s, Some(OTHER_TEAM)), None);
        assert_eq!(profile_in(&s, None), None);
        set_profile_in(
            &mut s,
            None,
            Some(chosen(
                "5b0c1d2e-3f40-4152-8364-758697a8b9ca",
                "Fundraising",
            )),
        );
        assert_eq!(profile_in(&s, Some(OTHER_TEAM)), None);
    }

    /// Switching to a workspace with no profile chosen says so in exactly one
    /// line; one with a profile chosen says nothing more.
    #[test]
    fn switching_to_a_workspace_with_no_profile_prints_one_line() {
        assert_eq!(
            no_profile_notice("the team workspace 100monkeys.ai"),
            "No profile chosen for the team workspace 100monkeys.ai; the account's defaults apply. Choose one with `aegis profile use`."
        );
        let mut s = session(LoginKind::Device, chrono::Utc::now());
        let notice = switch_notice(&s, Some(TEAM), "the team workspace 100monkeys.ai")
            .expect("a notice for a workspace with no profile");
        assert!(!notice.contains('\n'), "{notice}");
        assert_eq!(
            notice,
            no_profile_notice("the team workspace 100monkeys.ai")
        );
        set_profile_in(
            &mut s,
            Some(TEAM),
            Some(chosen("07993000-0000-4000-8000-000000000000", "100monkeys")),
        );
        assert_eq!(
            switch_notice(&s, Some(TEAM), "the team workspace 100monkeys.ai"),
            None
        );
        assert!(switch_notice(&s, None, "your personal workspace").is_some());
    }

    /// An API key is presented as stored and never refreshed; a device
    /// session's access token only while it is valid.
    #[test]
    fn an_api_key_is_presented_as_stored_and_never_refreshed() {
        let past = chrono::Utc::now() - chrono::Duration::days(1);
        assert_eq!(
            stored_key(&session(LoginKind::ApiKey, past), chrono::Utc::now()).as_deref(),
            Some("aegis_Mk7-key-marker")
        );
        assert_eq!(
            stored_key(&session(LoginKind::Device, past), chrono::Utc::now()),
            None
        );
    }

    fn listed() -> Vec<ListedProfile> {
        vec![
            ListedProfile {
                id: uuid::Uuid::parse_str("5b0c1d2e-3f40-4152-8364-758697a8b9ca").unwrap(),
                name: "Fundraising".to_string(),
            },
            ListedProfile {
                id: uuid::Uuid::parse_str("07993000-0000-4000-8000-000000000000").unwrap(),
                name: "100monkeys".to_string(),
            },
        ]
    }

    /// `aegis profile use` names a profile by its name or its id, and keeps
    /// both.
    #[test]
    fn a_profile_is_named_by_its_name_or_its_id() {
        for named in ["Fundraising", "5b0c1d2e-3f40-4152-8364-758697a8b9ca"] {
            let chosen = resolve_profile(named, &listed()).unwrap();
            assert_eq!(
                chosen.id.to_string(),
                "5b0c1d2e-3f40-4152-8364-758697a8b9ca",
                "{named}"
            );
            assert_eq!(chosen.name.as_deref(), Some("Fundraising"), "{named}");
        }
    }

    #[test]
    fn a_name_that_is_no_profile_is_refused_with_the_names_there_are() {
        let err = resolve_profile("Nope", &listed()).unwrap_err().to_string();
        assert!(
            err.contains("Fundraising") && err.contains("100monkeys"),
            "{err}"
        );
        assert!(err.contains("Nope"), "{err}");
    }

    /// The REST API takes a device session only: an API-key session is told
    /// so before a REST command is sent, rather than answered 401.
    #[test]
    fn an_api_key_session_is_told_rest_commands_take_a_device_session() {
        let told = rest_refusal(LoginKind::ApiKey).expect("refused");
        assert!(told.contains("aegis auth login"), "{told}");
        assert!(rest_refusal(LoginKind::Device).is_none());
    }

    /// What the commands that keep a choice in the stored session answer, by
    /// the command's name; empty for one that succeeds. No API listens at
    /// the address they are given.
    async fn stored_choice_commands() -> Vec<(&'static str, String)> {
        use crate::commands::profile::ProfileCommand;
        use crate::commands::workspace::WorkspaceCommand;
        use crate::output::OutputFormat::Text;

        let told = |result: Result<()>| result.err().map(|e| e.to_string()).unwrap_or_default();
        let named = ProfileCommand::Use {
            name: Some("Fundraising".to_string()),
            none: false,
        };
        let personal = WorkspaceCommand::Use {
            name: "personal".to_string(),
        };
        let used = crate::commands::profile::handle_command(named, "127.0.0.1", 1, Text).await;
        let cleared =
            crate::commands::profile::handle_command(ProfileCommand::Clear, "127.0.0.1", 1, Text)
                .await;
        let moved =
            crate::commands::workspace::handle_command(personal, "127.0.0.1", 1, Text).await;
        vec![
            ("aegis profile use", told(used)),
            ("aegis profile clear", told(cleared)),
            ("aegis workspace use", told(moved)),
        ]
    }

    /// DEC-93 clause 3 (CLAUSE-805, aegis-architecture ITEM-9): `AEGIS_KEY`
    /// bypasses profile storage as the bearer credential. With it set,
    /// `require_key` presents it as it is before any stored session is read,
    /// so a host with no `~/.aegis/auth.json` (a CI runner) still
    /// authenticates, where without it the same call is told to run
    /// `aegis auth login`; an empty `AEGIS_KEY` is no credential.
    ///
    /// Nothing a request is built from opens the store either
    /// (aegis-architecture ITEM-194): under a home whose `auth.json` cannot
    /// be opened, `api_client`, `selected_workspace`, `api_target` and
    /// `profile_for` still answer. Under a second home, whose store opens and
    /// holds a session signed in to another environment, acting in a team
    /// workspace, with a profile chosen, they answer the same: the local
    /// daemon, the person's own workspace, no profile and no web origin. This
    /// one test sets `AEGIS_KEY`, `AEGIS_AUTH_KEY` and `HOME` and restores
    /// them; no other test sets the first two, and `HOME_OF_A_TEST` keeps the
    /// other test that sets `HOME` out meanwhile.
    #[tokio::test]
    async fn aegis_key_is_the_bearer_credential_and_bypasses_the_stored_session() {
        const KEY: &str = "aegis_dec93clause3bearerkeymarker0000000000";
        let _home = HOME_OF_A_TEST.lock().await;
        let previous = std::env::var_os("AEGIS_KEY");
        let previous_home = std::env::var_os("HOME");
        let previous_auth_key = std::env::var_os("AEGIS_AUTH_KEY");
        // `AEGIS_ENV` names no environment here, as `env`'s own test leaves it.
        std::env::remove_var("AEGIS_ENV");
        let home = tempfile::tempdir().expect("a temporary home");
        std::fs::create_dir_all(home.path().join(".aegis")).expect("create ~/.aegis");
        std::fs::write(
            home.path().join(".aegis").join("auth.json"),
            b"not a sealed session store",
        )
        .expect("write an auth.json nothing can open");

        std::env::set_var("HOME", home.path());
        std::env::set_var("AEGIS_KEY", KEY);
        let presented = require_key().await;
        let kept_choices = stored_choice_commands().await;
        let shown = crate::commands::status::session_status(("127.0.0.1", 1))
            .await
            .map(|session| crate::commands::status::session_lines(&session));
        let workspace = selected_workspace().map_err(|e| e.to_string());
        let client = api_client(LOCAL_HOST, LOCAL_PORT)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string());
        let target = api_target(None, None);
        let unopened_profile = profile_for(None).map_err(|e| e.to_string());
        let read = env::aegis_key();

        // A second home, whose store opens: a session signed in to another
        // environment with an API key, acting in a team workspace, with a
        // profile chosen in the person's own.
        let signed_in_home = tempfile::tempdir().expect("a second temporary home");
        std::env::set_var("HOME", signed_in_home.path());
        std::env::set_var("AEGIS_AUTH_KEY", "a-test-store-key-for-item-194");
        let mut stored = session(LoginKind::ApiKey, chrono::Utc::now());
        stored.env = "stored.example".to_string();
        stored.workspace = Some(TEAM.to_string());
        set_profile_in(
            &mut stored,
            None,
            Some(chosen(
                "5b0c1d2e-3f40-4152-8364-758697a8b9ca",
                "Fundraising",
            )),
        );
        let store = profile::AuthStore {
            active_profile: stored.name.clone(),
            profiles: std::collections::HashMap::from([(stored.name.clone(), stored)]),
        };
        let saved = save_store(&store).map_err(|e| e.to_string());
        let stored_env = load_store()
            .map(|s| s.profiles.get(&s.active_profile).map(|p| p.env.clone()))
            .map_err(|e| e.to_string());
        let signed_in_target = api_target(None, None);
        let signed_in_workspace = selected_workspace().map_err(|e| e.to_string());
        let signed_in_profile = profile_for(None).map_err(|e| e.to_string());
        let signed_in_origin = web_origin();
        let signed_in_client = api_client(LOCAL_HOST, LOCAL_PORT)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string());

        std::env::set_var("AEGIS_KEY", "");
        let empty = env::aegis_key();

        match previous {
            Some(value) => std::env::set_var("AEGIS_KEY", value),
            None => std::env::remove_var("AEGIS_KEY"),
        }
        match previous_auth_key {
            Some(value) => std::env::set_var("AEGIS_AUTH_KEY", value),
            None => std::env::remove_var("AEGIS_AUTH_KEY"),
        }
        match previous_home {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }

        assert_eq!(presented.expect("AEGIS_KEY is presented"), KEY);
        for (command, refused) in kept_choices {
            assert!(
                refused.contains("AEGIS_KEY") && refused.contains(command),
                "{command} says why it changes no stored session: {refused}"
            );
        }
        let shown = shown.expect("aegis status shows the key in use");
        assert!(shown[0].contains("AEGIS_KEY"), "{shown:?}");
        assert!(
            shown.iter().any(|line| line.starts_with("Key's profile:")),
            "{shown:?}"
        );
        assert!(!shown.join("\n").contains(KEY), "the key is never shown");
        assert_eq!(
            workspace,
            Ok(None),
            "with AEGIS_KEY the workspace is not read from the stored session"
        );
        assert_eq!(
            client,
            Ok(()),
            "with AEGIS_KEY the API client opens no stored session"
        );
        assert_eq!(target, (LOCAL_HOST.to_string(), LOCAL_PORT));
        assert_eq!(
            unopened_profile,
            Ok(None),
            "with AEGIS_KEY no profile is read from a store that cannot be opened"
        );
        assert_eq!(read.as_deref(), Some(KEY));
        assert_eq!(saved, Ok(()), "the second home's store is written");
        assert_eq!(
            stored_env,
            Ok(Some("stored.example".to_string())),
            "the second home's store opens and holds the session"
        );
        assert_eq!(
            signed_in_target,
            (LOCAL_HOST.to_string(), LOCAL_PORT),
            "with AEGIS_KEY the API is not the stored session's environment"
        );
        assert_eq!(
            signed_in_workspace,
            Ok(None),
            "with AEGIS_KEY the stored session's workspace is not used"
        );
        assert_eq!(
            signed_in_profile,
            Ok(None),
            "with AEGIS_KEY the stored session's profile is not named"
        );
        assert_eq!(
            signed_in_origin, None,
            "with AEGIS_KEY the stored session's web origin is not used"
        );
        assert_eq!(
            signed_in_client,
            Ok(()),
            "with AEGIS_KEY the stored session's login kind refuses nothing"
        );
        assert!(
            empty.is_none(),
            "an empty AEGIS_KEY must not be a credential"
        );
    }
}
