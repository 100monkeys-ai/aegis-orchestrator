// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AegisProfile {
    pub name: String,
    /// Environment hostname, e.g. "myzaru.com"
    pub env: String,
    /// The Keycloak realm the session was signed in on: `zaru-consumer` for
    /// a person (the default), `aegis-system` for an operator
    /// (`aegis auth login --operator`). Refresh and logout use it.
    pub realm: String,
    /// The team workspace the CLI acts in, by its tenant id (`t-…`), sent
    /// as `X-Tenant-Id`; `None` is the person's own workspace. Chosen with
    /// `aegis workspace use`; the orchestrator checks the membership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub client_id: String,
    /// The session's access token. Prints redacted; stored as the bare string.
    pub access_key: aegis_orchestrator_core::domain::secrets::SensitiveString,
    /// The session's refresh token. Prints redacted; stored as the bare string.
    pub refresh_key: aegis_orchestrator_core::domain::secrets::SensitiveString,
    pub expires_at: DateTime<Utc>,
    pub roles: Vec<String>,
    pub scopes: Vec<String>,
    /// How the session signed in: the browser's device flow (the default),
    /// or an `aegis_*` API key (`aegis auth login --api-key`), held in
    /// `access_key` and never refreshed.
    #[serde(default, skip_serializing_if = "LoginKind::is_device")]
    pub login: LoginKind,
    /// The profile chosen with `aegis profile use` in each workspace, keyed
    /// by the team's tenant id or `personal`, named in every tool call made
    /// in that workspace as `_meta.profile`. A workspace with no entry names
    /// none, and the account's defaults (or an API key's own profile) apply.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub chosen_profiles: std::collections::BTreeMap<String, ChosenProfile>,
}

/// How a session signed in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginKind {
    /// The browser's device flow: a person's access and refresh tokens.
    #[default]
    Device,
    /// An `aegis_*` API key: its stored profile governs every call.
    ApiKey,
}

impl LoginKind {
    pub fn is_device(&self) -> bool {
        matches!(self, Self::Device)
    }

    /// The kind as `aegis status` names it.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Device => "device session",
            Self::ApiKey => "API key",
        }
    }
}

/// A profile chosen with `aegis profile use`: its id, which calls name, and
/// its name when it was read, for display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChosenProfile {
    pub id: uuid::Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ChosenProfile {
    /// `<name> (<id>)`, or the id alone.
    pub fn label(&self) -> String {
        match &self.name {
            Some(name) => format!("{name} ({})", self.id),
            None => self.id.to_string(),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct AuthStore {
    pub active_profile: String,
    pub profiles: HashMap<String, AegisProfile>,
}

fn auth_store_path() -> PathBuf {
    dirs_next::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".aegis")
        .join("auth.json")
}

pub fn load_store() -> Result<AuthStore> {
    let path = auth_store_path();
    if !path.exists() {
        return Ok(AuthStore::default());
    }
    let raw = std::fs::read(&path).context("Failed to read ~/.aegis/auth.json")?;
    let decrypted = decrypt_store(&raw)?;
    serde_json::from_slice(&decrypted)
        .context("Failed to read the stored session; run 'aegis auth login' again")
}

pub fn save_store(store: &AuthStore) -> Result<()> {
    let path = auth_store_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("Failed to create ~/.aegis directory")?;
    }
    let json = serde_json::to_vec_pretty(store)?;
    let encrypted = encrypt_store(&json)?;
    std::fs::write(&path, encrypted).context("Failed to write ~/.aegis/auth.json")?;
    Ok(())
}

/// What to do when no key protects the store (DEC-93 clause 3).
const NO_KEY: &str = "No key protects ~/.aegis/auth.json: the system keyring holds none and \
     cannot store one, and AEGIS_AUTH_KEY is not set. Set AEGIS_AUTH_KEY (or use AEGIS_KEY), \
     then run 'aegis auth login' again.";

/// The store's key from its secret: the system keyring's, else
/// `AEGIS_AUTH_KEY`'s. With neither there is no key (DEC-93 clause 3,
/// aegis-architecture ITEM-9): a key derived from the host name or a constant
/// let anyone who could read the file decrypt the session in it.
fn key_from_sources(
    keyring_secret: Option<String>,
    env_secret: Option<String>,
) -> Option<[u8; 32]> {
    use sha2::Digest;

    let secret = keyring_secret
        .filter(|s| !s.is_empty())
        .or(env_secret.filter(|s| !s.is_empty()))?;
    let hash = sha2::Sha256::digest(secret.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(&hash);
    Some(key)
}

fn keyring_entry() -> Option<keyring::Entry> {
    keyring::Entry::new("aegis-cli", "auth-store-key").ok()
}

/// The key the store is read with.
fn encryption_key() -> Result<[u8; 32]> {
    let stored = keyring_entry().and_then(|entry| entry.get_password().ok());
    key_from_sources(stored, std::env::var("AEGIS_AUTH_KEY").ok())
        .ok_or_else(|| anyhow::anyhow!(NO_KEY))
}

/// The key the store is written with: the one it is read with, else a random
/// secret created now and kept in the system keyring.
fn encryption_key_for_write() -> Result<[u8; 32]> {
    use aes_gcm::aead::{rand_core::RngCore, OsRng};

    if let Ok(key) = encryption_key() {
        return Ok(key);
    }
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut secret = String::with_capacity(64);
    for byte in bytes {
        secret.push_str(&format!("{byte:02x}"));
    }
    let entry = keyring_entry().ok_or_else(|| anyhow::anyhow!(NO_KEY))?;
    entry
        .set_password(&secret)
        .map_err(|_| anyhow::anyhow!(NO_KEY))?;
    key_from_sources(Some(secret), None).ok_or_else(|| anyhow::anyhow!(NO_KEY))
}

fn encrypt_store(plaintext: &[u8]) -> Result<Vec<u8>> {
    seal_with(&encryption_key_for_write()?, plaintext)
}

fn decrypt_store(data: &[u8]) -> Result<Vec<u8>> {
    open_with(&encryption_key()?, data)
}

fn seal_with(key_bytes: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>> {
    use aes_gcm::{
        aead::{rand_core::RngCore, Aead, KeyInit, OsRng},
        Aes256Gcm, Nonce,
    };

    let cipher = Aes256Gcm::new_from_slice(key_bytes)
        .map_err(|e| anyhow::anyhow!("Failed to init cipher: {e}"))?;

    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);

    let ciphertext = cipher
        .encrypt(nonce, plaintext)
        .map_err(|e| anyhow::anyhow!("Encryption failed: {e}"))?;

    let mut result = nonce_bytes.to_vec();
    result.extend(ciphertext);
    Ok(result)
}

fn open_with(key_bytes: &[u8; 32], data: &[u8]) -> Result<Vec<u8>> {
    use aes_gcm::{
        aead::{Aead, KeyInit},
        Aes256Gcm, Nonce,
    };

    if data.len() < 12 {
        anyhow::bail!("Auth store is corrupted (too short to contain nonce)");
    }
    let (nonce_bytes, ciphertext) = data.split_at(12);
    let cipher = Aes256Gcm::new_from_slice(key_bytes)
        .map_err(|e| anyhow::anyhow!("Failed to init cipher: {e}"))?;
    let nonce = Nonce::from_slice(nonce_bytes);
    cipher.decrypt(nonce, ciphertext).map_err(|_| {
        anyhow::anyhow!(
            "Failed to decrypt auth store. If AEGIS_AUTH_KEY changed, or the store was written \
             under the old host-name key, run 'aegis auth login' again."
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A profile as `~/.aegis/auth.json` stores it. Captured from the derived
    /// serde form while the keys were `String`s.
    const PROFILE_FIXTURE: &str = r#"{"name":"default","env":"dev.example.com","realm":"zaru-consumer","workspace":"t-465fa94f-36a6-464b-b82d-88f2bc07b03e","client_id":"aegis-cli","access_key":"Mk7-profile-access-key-marker","refresh_key":"Mk7-profile-refresh-key-marker","expires_at":"2026-09-28T00:00:00Z","roles":["user"],"scopes":["openid"]}"#;

    #[test]
    fn aegis_profile_debug_does_not_print_the_keys() {
        let profile: AegisProfile = serde_json::from_str(PROFILE_FIXTURE).unwrap();
        let printed = format!("{profile:?}");
        for marker in [
            "Mk7-profile-access-key-marker",
            "Mk7-profile-refresh-key-marker",
        ] {
            assert!(
                !printed.contains(marker),
                "AegisProfile's Debug printed a key: {printed}"
            );
        }
        assert!(
            printed.contains("dev.example.com"),
            "Debug lost the env: {printed}"
        );
    }

    #[test]
    fn aegis_profile_stored_form_is_unchanged() {
        let profile: AegisProfile = serde_json::from_str(PROFILE_FIXTURE).unwrap();
        assert_eq!(serde_json::to_string(&profile).unwrap(), PROFILE_FIXTURE);
    }

    /// A session holds the profile chosen with `aegis profile use` per
    /// workspace, keyed by the team's tenant id or `personal`, by id and
    /// name, and how it signed in; all are kept as stored.
    #[test]
    fn a_session_keeps_each_workspaces_profile_and_its_login_kind() {
        let mut profile: AegisProfile = serde_json::from_str(PROFILE_FIXTURE).unwrap();
        assert_eq!(profile.login, LoginKind::Device);
        assert!(profile.chosen_profiles.is_empty());
        profile.login = LoginKind::ApiKey;
        let team = "t-465fa94f-36a6-464b-b82d-88f2bc07b03e";
        profile.chosen_profiles.insert(
            team.to_string(),
            ChosenProfile {
                id: uuid::Uuid::parse_str("5b0c1d2e-3f40-4152-8364-758697a8b9ca").unwrap(),
                name: Some("Fundraising".to_string()),
            },
        );
        profile.chosen_profiles.insert(
            "personal".to_string(),
            ChosenProfile {
                id: uuid::Uuid::parse_str("07993000-0000-4000-8000-000000000000").unwrap(),
                name: None,
            },
        );
        let stored = serde_json::to_string(&profile).unwrap();
        let read: AegisProfile = serde_json::from_str(&stored).unwrap();
        assert_eq!(read.login, LoginKind::ApiKey);
        assert_eq!(read.chosen_profiles, profile.chosen_profiles);
        let value: serde_json::Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(value["login"], "api_key");
        assert_eq!(
            value["chosen_profiles"],
            serde_json::json!({
                team: {"id": "5b0c1d2e-3f40-4152-8364-758697a8b9ca", "name": "Fundraising"},
                "personal": {"id": "07993000-0000-4000-8000-000000000000"},
            })
        );
    }

    // DEC-93 clause 3 (aegis-architecture ITEM-9): ~/.aegis/auth.json is
    // unreadable without a secret. The key comes from the system keyring or
    // AEGIS_AUTH_KEY, never from HOSTNAME or a constant.
    #[test]
    fn no_key_is_derived_without_the_keyring_or_aegis_auth_key() {
        assert!(key_from_sources(None, None).is_none());
        assert!(key_from_sources(None, Some(String::new())).is_none());
    }

    #[test]
    fn a_store_sealed_under_one_key_opens_only_under_that_key() {
        let key_a = key_from_sources(None, Some("a".to_string())).unwrap();
        let key_b = key_from_sources(None, Some("b".to_string())).unwrap();
        let sealed = seal_with(&key_a, b"{}").unwrap();
        assert!(open_with(&key_b, &sealed).is_err());
        assert_eq!(open_with(&key_a, &sealed).unwrap(), b"{}");
    }

    #[test]
    fn the_key_is_not_derived_from_hostname() {
        let source = include_str!("profile.rs");
        assert!(!source.contains(concat!("env::var(\"HOST", "NAME\")")));
        assert!(!source.contains(concat!("\"aegis-", "local\"")));
    }
}
