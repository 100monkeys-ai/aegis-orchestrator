// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # What a call to the SeaweedFS filer carries
//!
//! With `spec.storage.seaweedfs.sign_calls`, each HTTP call to the filer
//! carries a token of its own: HMAC-SHA256 (the only kind SeaweedFS checks),
//! for one method and the one path the call names, good for a minute. A read
//! is signed with the read key and any other call with the write key, the two
//! keys of the filer's `security.toml` (`jwt.filer_signing` and
//! `jwt.filer_signing.read`). A filer that holds no key takes a signed call as
//! any other, so the orchestrator signs first and the filers ask afterwards.
//!
//! The filer also accepts a token without an end, and one that names no path
//! opens the whole store. Neither can be made here.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Signs the calls of `SeaweedFSAdapter`

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::header::HeaderValue;
use reqwest::Method;
use serde::Serialize;

use crate::domain::secrets::{AccessContext, SensitiveString};
use crate::domain::storage::{check_plain_storage_path, StorageError};
use crate::infrastructure::secrets_manager::SecretsManager;

/// Where OpenBao holds the filer's signing keys, as the fields `write` and
/// `read`.
pub const SIGNING_KEYS_ENGINE: &str = "aegis-system/kv";
pub const SIGNING_KEYS_PATH: &str = "storage/filer-signing";

/// How long a token is good for.
const TOKEN_LIFE: Duration = Duration::from_secs(60);

/// The fewest bytes a signing key has: as many as the signature's.
const SHORTEST_KEY: usize = 32;

/// The claims the filer reads (`weed/security/jwt.go`, `SeaweedFilerClaims`).
#[derive(Serialize)]
struct FilerClaims<'a> {
    allowed_methods: [&'a str; 1],
    allowed_prefixes: Vec<&'a str>,
    exp: u64,
}

/// The filer's two signing keys.
#[derive(Debug, Clone)]
pub struct FilerSigningKeys {
    write: SensitiveString,
    read: SensitiveString,
}

impl FilerSigningKeys {
    /// # Errors
    ///
    /// A key shorter than 32 bytes, or the same key twice. The error names
    /// the field, never a key.
    pub fn new(write: SensitiveString, read: SensitiveString) -> Result<Self, StorageError> {
        for (name, key) in [("write", &write), ("read", &read)] {
            if key.expose().len() < SHORTEST_KEY {
                return Err(StorageError::Unavailable(format!(
                    "the file store's {name} signing key is shorter than {SHORTEST_KEY} bytes"
                )));
            }
        }
        if write == read {
            return Err(StorageError::Unavailable(
                "the file store's write and read signing keys are the same".to_string(),
            ));
        }
        Ok(Self { write, read })
    }

    /// The keys OpenBao holds.
    pub async fn load(secrets: &SecretsManager) -> anyhow::Result<Self> {
        let context = AccessContext::system("orchestrator");
        let mut keys = Vec::with_capacity(2);
        for field in ["write", "read"] {
            let key = secrets
                .read_secret_field(SIGNING_KEYS_ENGINE, SIGNING_KEYS_PATH, field, &context)
                .await
                .with_context(|| {
                    format!(
                        "spec.storage.seaweedfs.sign_calls: reading \
                         {SIGNING_KEYS_ENGINE}/{SIGNING_KEYS_PATH}#{field}"
                    )
                })?;
            keys.push(key);
        }
        let read = keys.pop().unwrap_or_default();
        let write = keys.pop().unwrap_or_default();
        Ok(Self::new(write, read)?)
    }

    /// The `Authorization` of a call of `method` on `path`, made at `now`.
    /// `moved_from` is the source of a move, which the filer checks too.
    ///
    /// # Errors
    ///
    /// A path that is not plain names, or that names the store's root.
    pub(crate) fn authorization(
        &self,
        method: &Method,
        path: &str,
        moved_from: Option<&str>,
        now: SystemTime,
    ) -> Result<HeaderValue, StorageError> {
        let mut allowed_prefixes = vec![one_path(path)?];
        if let Some(from) = moved_from {
            allowed_prefixes.push(one_path(from)?);
        }
        let end = now + TOKEN_LIFE;
        let claims = FilerClaims {
            allowed_methods: [method.as_str()],
            allowed_prefixes,
            exp: end
                .duration_since(UNIX_EPOCH)
                .map_err(|_| not_signed())?
                .as_secs(),
        };
        let key = match *method {
            Method::GET | Method::HEAD => &self.read,
            _ => &self.write,
        };
        let token = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(key.expose().as_bytes()),
        )
        .map_err(|_| not_signed())?;
        let mut value =
            HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| not_signed())?;
        // Kept out of every debug form of the request.
        value.set_sensitive(true);
        Ok(value)
    }
}

fn not_signed() -> StorageError {
    StorageError::Unavailable("the call to the file store could not be signed".to_string())
}

/// `path` as a token's prefix, which opens it and what lies under it.
fn one_path(path: &str) -> Result<&str, StorageError> {
    check_plain_storage_path(path)?;
    let prefix = path.trim_end_matches('/');
    if !prefix.starts_with('/') {
        return Err(StorageError::InvalidPath(format!(
            "{} is not a path under the file store's root",
            path.escape_debug()
        )));
    }
    Ok(prefix)
}
