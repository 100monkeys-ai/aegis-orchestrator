// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The connections that hold an App's key, and the short-lived tokens fetched
//! with them (AEGIS ADR-157, Update of 2026-12-30, R12).
//!
//! The key is written to the vault and read there to sign for a token; it is
//! sent nowhere and answered to nobody. A token is kept in this process alone.
//! No error here says more of a refused exchange than its status.

use super::*;
use crate::domain::app_connection::{AppConnection, AppRepository, AppSettings};
use crate::domain::provider_api::APP_CONNECTION;
use chrono::SubsecRound as _;

/// The field of a connection's own path in OpenBao that holds the key.
const KEY_FIELD: &str = "private_key";
/// How far back a signature is dated, for a provider whose clock is behind,
/// and how far ahead it ends: the provider takes ten minutes at most.
const SIGNED_BACK_SECS: i64 = 60;
const SIGNED_AHEAD_SECS: i64 = 9 * 60;
/// How often a replacement is stored again over a connection that was only
/// renamed meanwhile.
const RENAMES_FOLLOWED: usize = 3;

/// An App's key with the App and the installation it is for, as its owner
/// gives them.
#[derive(Debug)]
pub struct AppKey {
    pub app_id: String,
    pub installation_id: String,
    /// The text of the key file; kept only in OpenBao.
    pub private_key: SensitiveString,
}

impl AppKey {
    /// Its settings, once both ids are numbers and the key can sign.
    fn checked(&self) -> Result<AppSettings, CredentialError> {
        let settings = AppSettings::checked(&self.app_id, &self.installation_id)
            .map_err(CredentialError::InvalidAppConnection)?;
        if signed(&settings, &self.private_key).is_none() {
            return Err(CredentialError::InvalidAppConnection(
                "private_key must be the App's RSA key, the whole text of its .pem file".into(),
            ));
        }
        Ok(settings)
    }
}

/// Command object for [`CredentialManagementService::store_app_connection`].
#[derive(Debug)]
pub struct StoreAppConnection {
    pub owner_user_id: String,
    pub tenant_id: TenantId,
    pub label: String,
    pub key: AppKey,
}

/// A token asked for one call of a provider state.
#[derive(Debug, Clone, Copy)]
pub struct AppTokenCall<'a> {
    pub tenant_id: &'a TenantId,
    pub user_id: &'a str,
    pub agent_id: AgentId,
    /// The run it is for, where it is for one; the use is recorded either way.
    pub run: Option<uuid::Uuid>,
    /// The connection as the plan or the apply named it.
    pub app: &'a AppConnection,
    pub rights: &'a BTreeMap<String, String>,
    /// The one repository it is for; none for an object that stands in none.
    pub repository: Option<&'a AppRepository>,
}

/// What a token is fetched and kept for: another key, installation, set of
/// rights or repository is another token.
#[derive(Clone, PartialEq, Eq, Hash)]
struct TokenKey {
    connection: CredentialBindingId,
    replaced_at: Option<chrono::DateTime<Utc>>,
    settings: AppSettings,
    rights: BTreeMap<String, String>,
    repository: Option<AppRepository>,
}

#[derive(Clone, serde::Deserialize)]
struct AppToken {
    token: SensitiveString,
    expires_at: chrono::DateTime<Utc>,
    /// What the provider says it may do.
    #[serde(default)]
    permissions: Option<BTreeMap<String, String>>,
    /// `selected` where it is for the `repositories` alone.
    #[serde(default)]
    repository_selection: Option<String>,
    #[serde(default)]
    repositories: Option<Vec<TokenRepository>>,
}

#[derive(Clone, serde::Deserialize)]
struct TokenRepository {
    /// With its owner; empty where the provider does not say it.
    #[serde(default)]
    full_name: String,
}

/// How much a right allows; more than any known one where it is not known.
fn level(right: &str) -> u8 {
    match right {
        "read" => 1,
        "write" => 2,
        "admin" => 3,
        _ => u8::MAX,
    }
}

/// Whether `given` allows more than `asked`. The provider adds the reading of
/// metadata to every token.
fn exceeds(given: &BTreeMap<String, String>, asked: &BTreeMap<String, String>) -> bool {
    given.iter().any(|(name, given)| {
        let always = if name == "metadata" { level("read") } else { 0 };
        let most = asked.get(name).map_or(0, |right| level(right)).max(always);
        level(given) > most
    })
}

impl AppToken {
    /// Why it is not used for `asked`: it may do more, or does not say what it
    /// may do.
    fn refusal(&self, asked: &TokenKey) -> Option<&'static str> {
        let Some(given) = &self.permissions else {
            return Some("the provider did not say which rights its token has, and it was not used");
        };
        if exceeds(given, &asked.rights) {
            return Some(
                "the provider gave a token with more rights than were asked for, and it was not used",
            );
        }
        // The request takes names alone, and the provider looks for them in the
        // account the App is installed in, whatever owner the state names.
        let repository = asked.repository.as_ref()?.full_name();
        let alone = self.repository_selection.as_deref() == Some("selected")
            && matches!(
                self.repositories.as_deref(),
                Some([only]) if only.full_name.eq_ignore_ascii_case(&repository)
            );
        (!alone).then_some(
            "the provider did not give a token for the state's one repository alone, and it was not used",
        )
    }

    fn lasts(&self) -> bool {
        self.expires_at > Utc::now() + chrono::Duration::seconds(ACCESS_TOKEN_REFRESH_MARGIN_SECS)
    }
}

/// Where tokens are fetched, and those that still last.
pub(super) struct AppTokens {
    address: String,
    http: reqwest::Client,
    kept: parking_lot::Mutex<HashMap<TokenKey, AppToken>>,
}

impl Default for AppTokens {
    fn default() -> Self {
        Self {
            address: crate::domain::node_config::AppConnectionsConfig::default().token_address,
            // A redirect would carry the signature to another address, and so
            // would a proxy that the process's environment names.
            http: reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("a client without redirects and proxies must build"),
            kept: parking_lot::Mutex::default(),
        }
    }
}

impl AppTokens {
    fn kept(&self, key: &TokenKey) -> Option<SensitiveString> {
        let kept = self.kept.lock();
        kept.get(key)
            .filter(|token| token.lasts())
            .map(|token| token.token.clone())
    }

    /// Keep `token`, and drop what no call can use any more: a token about to
    /// end, and one of the same connection before it was last replaced.
    fn keep(&self, key: TokenKey, token: AppToken) {
        let mut kept = self.kept.lock();
        kept.retain(|other, token| {
            token.lasts()
                && (other.connection != key.connection
                    || (other.replaced_at == key.replaced_at && other.settings == key.settings))
        });
        kept.insert(key, token);
    }

    async fn fetch(
        &self,
        asked: &TokenKey,
        private_key: &SensitiveString,
    ) -> Result<AppToken, String> {
        let settings = &asked.settings;
        let signed = signed(settings, private_key)
            .ok_or("its key cannot sign; replace the key of the connection")?;
        let address = format!(
            "{}/app/installations/{}/access_tokens",
            self.address.trim_end_matches('/'),
            settings.installation_id
        );
        let mut body = serde_json::json!({ "permissions": asked.rights });
        if let Some(repository) = &asked.repository {
            body["repositories"] = serde_json::json!([repository.name]);
        }
        let answer = self
            .http
            .post(address)
            .bearer_auth(signed.expose())
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
            .header("user-agent", "aegis-orchestrator")
            .json(&body)
            .send()
            .await
            .map_err(|_| "the provider's address for tokens could not be reached")?;
        let status = answer.status().as_u16();
        if status != 201 {
            return Err(format!("the provider refused it with status {status}"));
        }
        // An error of the parser could quote what it read.
        let token: AppToken = answer
            .json()
            .await
            .map_err(|_| "the provider's answer holds no token")?;
        match token.refusal(asked) {
            Some(why) => Err(why.into()),
            None => Ok(token),
        }
    }
}

#[derive(serde::Serialize)]
struct Claims<'a> {
    iat: i64,
    exp: i64,
    iss: &'a str,
}

/// The App's own signature, by which it asks for a token; none for a text
/// that is no key.
fn signed(settings: &AppSettings, private_key: &SensitiveString) -> Option<SensitiveString> {
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(private_key.expose().as_bytes()).ok()?;
    let now = Utc::now().timestamp();
    let claims = Claims {
        iat: now - SIGNED_BACK_SECS,
        exp: now + SIGNED_AHEAD_SECS,
        iss: &settings.app_id,
    };
    let header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    jsonwebtoken::encode(&header, &claims, &key)
        .ok()
        .map(SensitiveString::new)
}

/// Date `binding` as replaced now, always later than the last time, and as
/// exactly as PostgreSQL keeps a time.
fn date_replaced(binding: &mut UserCredentialBinding) {
    let now = Utc::now().trunc_subsecs(6);
    let last = binding.metadata.secret_replaced_at;
    binding.metadata.secret_replaced_at = Some(last.map_or(now, |last| {
        now.max(last + chrono::Duration::milliseconds(1))
    }));
    binding.updated_at = now;
}

/// Whether `stored` is `known` with nothing but another name.
fn only_renamed(known: &UserCredentialBinding, stored: &UserCredentialBinding) -> bool {
    let mut renamed = known.clone();
    renamed.metadata.label.clone_from(&stored.metadata.label);
    renamed.updated_at = stored.updated_at;
    match (serde_json::to_value(&renamed), serde_json::to_value(stored)) {
        (Ok(renamed), Ok(stored)) => renamed == stored,
        _ => false,
    }
}

/// Whether `binding` is `user_id`'s and stored in the workspace the call acts
/// in. Unlike their other personal bindings, one that is stored in their own
/// workspace is none in a team's: each workspace holds its own.
fn stored_here(binding: &UserCredentialBinding, tenant_id: &TenantId, user_id: &str) -> bool {
    binding.owner_user_id == user_id && &binding.tenant_id == tenant_id
}

/// `binding` as a plan or an apply names it, where it is an active connection
/// that holds an App's key.
fn app_of(binding: &UserCredentialBinding) -> Option<AppConnection> {
    let fits = binding.credential_type == CredentialType::App
        && binding.provider.as_str() == APP_CONNECTION
        && binding.scope == CredentialScope::Personal
        && binding.status == CredentialStatus::Active;
    let app = binding.metadata.app.as_ref().filter(|_| fits)?;
    // Also of a row that was written by hand.
    let settings = AppSettings::checked(&app.app_id, &app.installation_id).ok()?;
    Some(AppConnection {
        id: binding.id,
        label: binding.metadata.label.clone(),
        settings,
    })
}

impl StandardCredentialManagementService {
    /// Fetch the tokens of App connections at `address`; the node's
    /// configuration alone names it.
    pub fn with_app_token_address(mut self, address: impl Into<String>) -> Self {
        self.app_tokens.address = address.into();
        self
    }

    pub(super) async fn store_app(
        &self,
        cmd: StoreAppConnection,
    ) -> anyhow::Result<UserCredentialBinding> {
        let StoreAppConnection {
            owner_user_id,
            tenant_id,
            label,
            key,
        } = cmd;
        let label = crate::domain::credential::checked_label(&label)
            .ok_or(CredentialError::LabelRefused)?;
        let settings = key.checked()?;
        let scope = CredentialScope::Personal;
        self.hold_new_credential(&owner_user_id, &tenant_id, &scope)
            .await?;
        let id = CredentialBindingId::new();
        let secret_path = user_credential_path(&tenant_id, &owner_user_id, &id);
        let now = Utc::now();
        let binding = UserCredentialBinding {
            id,
            owner_user_id: owner_user_id.clone(),
            tenant_id: tenant_id.clone(),
            credential_type: CredentialType::App,
            provider: CredentialProvider::new(APP_CONNECTION),
            secret_path,
            scope,
            status: CredentialStatus::Active,
            metadata: CredentialMetadata {
                label,
                tags: None,
                service_url: None,
                external_account_id: None,
                oauth_scopes: None,
                mailbox: None,
                reach: None,
                calendar: None,
                credential_template: None,
                secret_replaced_at: None,
                app: Some(settings),
            },
            grants: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        // A write without an answer may have been made all the same.
        let stored = match self
            .write_app_key(&binding.secret_path, key.private_key)
            .await
        {
            Ok(()) => self.repo.save(&binding).await,
            Err(e) => Err(e),
        };
        if let Err(refused) = stored {
            self.owe_if_unnamed(&binding).await;
            return Err(refused);
        }
        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialCreated {
                binding_id: id,
                owner_user_id,
                tenant_id,
                provider: binding.provider.clone(),
                credential_type: CredentialType::App,
            });
        Ok(binding)
    }

    /// Replace the key of `user_id`'s own connection `id`; none when it is no
    /// active one of theirs, whoever else may manage their connections, or is
    /// revoked meanwhile. Another App or installation ends the standing
    /// choices made on the connection. Any other change made meanwhile stands,
    /// and this one is refused: before the key is written with
    /// [`CredentialError::ChangedMeanwhile`], after it with
    /// [`CredentialError::KeyWithoutItsApp`]. A new name refuses nothing once
    /// the key is written. The key's audit row is written with it, whatever
    /// becomes of the rest; it says so where the vault's answer did not come.
    pub(super) async fn replace_app(
        &self,
        user_id: &str,
        tenant_id: &TenantId,
        id: &CredentialBindingId,
        key: AppKey,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        let found = self.repo.find_by_id(id).await?;
        let Some(mut binding) = found.filter(|binding| {
            stored_here(binding, tenant_id, user_id)
                && binding.credential_type == CredentialType::App
                && binding.status == CredentialStatus::Active
        }) else {
            return Ok(None);
        };
        let settings = key.checked()?;
        let moves = binding.metadata.app.as_ref() != Some(&settings);
        if moves {
            self.end_standing_choices(&binding).await?;
        }
        // Before the key is written, so that a token of the old one ends, and
        // after it: a member that read the old key in between keeps what it
        // fetched under the first date.
        let as_read = binding.updated_at;
        date_replaced(&mut binding);
        if let Err(refused) = self.save_change(&binding, as_read).await {
            return self.none_if_revoked(id, refused).await;
        }
        let rotated = VaultAction::BindingRotated;
        if let Err(refused) = self
            .write_app_key(&binding.secret_path, key.private_key)
            .await
        {
            // It may have been made all the same, and the connection may have
            // been revoked and its path emptied before it came.
            self.owe_if_unnamed(&binding).await;
            self.record_outcome(rotated, &binding, None, user_id, OUTCOME_UNKNOWN)
                .await;
            return Err(refused);
        }
        self.record_act(rotated, &binding, None, user_id).await;
        let dated = binding.clone();
        binding.metadata.app = Some(settings);
        date_replaced(&mut binding);
        if let Err(refused) = self.save_with_its_key(&dated, &mut binding).await {
            tracing::warn!(
                error = %refused,
                connection = %id,
                "an App's key was replaced and its connection could not be stored with it"
            );
            // It may be stored all the same, and only its answer lost.
            if moves {
                if let Err(e) = self.end_standing_choices(&binding).await {
                    tracing::error!(
                        error = %e,
                        connection = %id,
                        "the standing choices of a connection whose App or installation may have changed could not be ended"
                    );
                }
            }
            self.owe_if_unnamed(&dated).await;
            let revoked = self
                .none_if_revoked(id, CredentialError::KeyWithoutItsApp.into())
                .await
                .map_err(|_| CredentialError::KeyWithoutItsApp)?;
            // Its vault path was emptied, perhaps before the new key came. The
            // delete is owed; this is the fast way.
            let path = &binding.secret_path;
            let ctx = AccessContext::system(CREDENTIAL_SERVICE);
            let _ = self
                .secrets
                .delete_secret(&path.effective_mount(), path.path(), &ctx)
                .await;
            return Ok(revoked);
        }
        if moves {
            // One that was made while the key was written is for the old one.
            self.end_standing_choices(&binding).await?;
        }
        self.event_bus
            .publish_credential_event(CredentialEvent::CredentialRotated {
                binding_id: binding.id,
                tenant_id: binding.tenant_id.clone(),
            });
        Ok(Some(binding))
    }

    /// Store `replaced`, whose key was just written, over the row that was
    /// stored as `dated` before it. A row that was only renamed since keeps
    /// its new name, which `replaced` then has too; any other change refuses.
    async fn save_with_its_key(
        &self,
        dated: &UserCredentialBinding,
        replaced: &mut UserCredentialBinding,
    ) -> anyhow::Result<()> {
        let mut as_read = dated.updated_at;
        for _ in 0..RENAMES_FOLLOWED {
            let Err(refused) = self.save_change(replaced, as_read).await else {
                return Ok(());
            };
            if !matches!(
                refused.downcast_ref(),
                Some(CredentialError::ChangedMeanwhile)
            ) {
                return Err(refused);
            }
            let stored = self.repo.find_by_id(&replaced.id).await?;
            let Some(stored) = stored.filter(|stored| only_renamed(dated, stored)) else {
                return Err(refused);
            };
            as_read = stored.updated_at;
            replaced.metadata.label = stored.metadata.label;
            // Later than the row it is stored over, whoever's clock dated that.
            replaced.updated_at = replaced
                .updated_at
                .max(as_read + chrono::Duration::milliseconds(1));
        }
        Err(CredentialError::ChangedMeanwhile.into())
    }

    /// End every "always" made on `binding`. Without an approval store there
    /// is none.
    async fn end_standing_choices(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        if let Some(policies) = self.approval_policies.get() {
            policies
                .revoke_binding_policies(&binding.id.0.to_string(), Utc::now())
                .await?;
        }
        Ok(())
    }

    /// None where the connection `id`, a change of which was `refused`, is no
    /// active one any more; else that refusal.
    async fn none_if_revoked(
        &self,
        id: &CredentialBindingId,
        refused: anyhow::Error,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        match self.repo.find_by_id(id).await? {
            Some(stored) if stored.status == CredentialStatus::Active => Err(refused),
            _ => Ok(None),
        }
    }

    async fn write_app_key(&self, path: &SecretPath, key: SensitiveString) -> anyhow::Result<()> {
        let fields = HashMap::from([(KEY_FIELD.to_string(), key)]);
        let ctx = AccessContext::system(CREDENTIAL_SERVICE);
        self.secrets
            .write_secret(&path.effective_mount(), path.path(), fields, &ctx)
            .await?;
        Ok(())
    }

    pub(super) async fn apps_of(
        &self,
        tenant_id: &TenantId,
        user_id: &str,
    ) -> anyhow::Result<Vec<AppConnection>> {
        let mut bindings = self.repo.find_by_owner(tenant_id, user_id).await?;
        bindings.retain(|binding| stored_here(binding, tenant_id, user_id));
        bindings.sort_by_key(|binding| (binding.created_at, binding.id.0));
        Ok(bindings.iter().filter_map(app_of).collect())
    }

    /// A token for `call`. The connection is read from the store for each, so
    /// that one replaced or removed on another member serves none here, and so
    /// are the team and its person's membership.
    pub(super) async fn token_of_app(
        &self,
        call: &AppTokenCall<'_>,
    ) -> Result<SensitiveString, String> {
        if !self
            .carries_connections_in(call.tenant_id, call.user_id)
            .await
        {
            return Err("you were not found as an active member of its active team".into());
        }
        let found = self.repo.find_by_id(&call.app.id).await.map_err(|e| {
            tracing::error!(error = %e, connection = %call.app.id, "an App's connection could not be read");
            "the connection could not be read"
        })?;
        let binding = found
            .filter(|binding| stored_here(binding, call.tenant_id, call.user_id))
            .ok_or("it is no active connection of yours any more")?;
        let now = app_of(&binding).ok_or("it is no active connection of yours any more")?;
        if now.settings != call.app.settings {
            return Err("its App or its installation changed meanwhile".into());
        }
        let key = TokenKey {
            connection: binding.id,
            replaced_at: binding.metadata.secret_replaced_at,
            settings: now.settings,
            rights: call.rights.clone(),
            repository: call.repository.cloned(),
        };
        let token = match self.app_tokens.kept(&key) {
            Some(token) => token,
            None => {
                let private_key = self.app_key(&binding, call).await?;
                let token = self.app_tokens.fetch(&key, &private_key).await?;
                let value = token.token.clone();
                self.app_tokens.keep(key, token);
                value
            }
        };
        self.record_act(
            VaultAction::ToolValueUsed,
            &binding,
            call.run,
            call.user_id,
        )
        .await;
        Ok(token)
    }

    async fn app_key(
        &self,
        binding: &UserCredentialBinding,
        call: &AppTokenCall<'_>,
    ) -> Result<SensitiveString, String> {
        let ctx = match call.run {
            Some(run) => AccessContext::for_execution(
                call.user_id,
                crate::domain::execution::ExecutionId(run),
                call.agent_id,
            ),
            None => AccessContext::system(CREDENTIAL_SERVICE),
        };
        let path = &binding.secret_path;
        // Another member may have replaced it a moment ago.
        let stored = self
            .secrets
            .read_secret_live(&path.effective_mount(), path.path(), &ctx)
            .await;
        let key = stored.ok().and_then(|mut fields| fields.remove(KEY_FIELD));
        key.ok_or_else(|| "its key could not be read from the vault".to_string())
    }
}
