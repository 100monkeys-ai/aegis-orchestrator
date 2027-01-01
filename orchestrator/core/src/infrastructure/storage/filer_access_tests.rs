// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a call to the SeaweedFS filer carries (`filer_access`): the filer's
//! own rule for a token is applied here to the tokens the adapter sends.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use reqwest::header::HeaderValue;
use reqwest::Method;
use serde::Deserialize;

use super::filer_access::{FilerSigningKeys, SIGNING_KEYS_ENGINE, SIGNING_KEYS_PATH};
use super::SeaweedFSAdapter;
use crate::domain::node_config::SeaweedFSConfig;
use crate::domain::secrets::{SecretStore, SensitiveString};
use crate::domain::storage::{StorageError, StorageProvider};
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};

const WRITE: &str = "write-key-of-the-tests-0123456789abcdef";
const READ: &str = "read-key-of-the-tests-0123456789abcdef";

fn keys() -> FilerSigningKeys {
    FilerSigningKeys::new(WRITE.into(), READ.into()).unwrap()
}

#[derive(Debug, Deserialize)]
struct Claims {
    allowed_methods: Vec<String>,
    allowed_prefixes: Vec<String>,
    exp: u64,
}

/// The claims of the token in `authorization`, if `key` signed it.
fn claims(authorization: &str, key: &str) -> Option<Claims> {
    let token = authorization.strip_prefix("Bearer ")?;
    let mut rule = Validation::new(Algorithm::HS256);
    rule.validate_exp = false;
    jsonwebtoken::decode::<Claims>(token, &DecodingKey::from_secret(key.as_bytes()), &rule)
        .ok()
        .map(|t| t.claims)
}

/// Whether the filer lets a call of `method` on `path` through: the token is
/// signed with the key it checks, names the method, and has a prefix that is
/// the path or a folder above it.
fn opens(authorization: &str, key: &str, method: &str, path: &str) -> bool {
    claims(authorization, key).is_some_and(|c| {
        c.allowed_methods.iter().any(|m| m == method)
            && c.allowed_prefixes
                .iter()
                .any(|p| path == p || path.starts_with(&format!("{p}/")))
    })
}

fn sent(value: &HeaderValue) -> String {
    value.to_str().unwrap().to_string()
}

#[derive(Debug, Clone)]
struct Call {
    method: String,
    path: String,
    authorization: Option<String>,
}

type Calls = Arc<Mutex<Vec<Call>>>;

/// A filer that answers every call `status` and `{}`, and the calls it got.
async fn filer(status: usize) -> (mockito::ServerGuard, Calls) {
    let mut server = mockito::Server::new_async().await;
    let calls = Calls::default();
    for method in ["GET", "PUT", "POST", "DELETE"] {
        let seen = calls.clone();
        server
            .mock(method, mockito::Matcher::Any)
            .match_request(move |request| {
                let authorization = request
                    .header("authorization")
                    .first()
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                seen.lock().unwrap().push(Call {
                    method: request.method().to_string(),
                    path: request.path().to_string(),
                    authorization,
                });
                true
            })
            .with_status(status)
            .with_body("{}")
            .create_async()
            .await;
    }
    (server, calls)
}

#[test]
fn a_token_opens_its_path_for_its_method_only() {
    let now = SystemTime::now();
    let read = sent(
        &keys()
            .authorization(&Method::GET, "/t-a/vol/x", None, now)
            .unwrap(),
    );
    assert!(opens(&read, READ, "GET", "/t-a/vol/x"));
    assert!(!opens(&read, READ, "DELETE", "/t-a/vol/x"));
    assert!(!opens(&read, WRITE, "GET", "/t-a/vol/x"));

    for method in [Method::PUT, Method::POST, Method::DELETE] {
        let write = sent(
            &keys()
                .authorization(&method, "/t-a/vol/x", None, now)
                .unwrap(),
        );
        assert!(opens(&write, WRITE, method.as_str(), "/t-a/vol/x"));
        assert!(!opens(&write, READ, method.as_str(), "/t-a/vol/x"));
        assert!(!opens(&write, WRITE, "GET", "/t-a/vol/x"));
    }
}

#[test]
fn a_token_for_one_tenants_volume_does_not_open_anothers() {
    let token = sent(
        &keys()
            .authorization(&Method::PUT, "/t-a/vol/", None, SystemTime::now())
            .unwrap(),
    );
    assert!(opens(&token, WRITE, "PUT", "/t-a/vol/x"));
    for other in ["/t-b/vol", "/t-b/vol/x", "/t-a/vol2/x", "/t-a", "/"] {
        assert!(!opens(&token, WRITE, "PUT", other), "{other}");
    }
}

#[test]
fn every_token_ends_within_a_minute() {
    let now = SystemTime::now();
    let seconds = now.duration_since(UNIX_EPOCH).unwrap().as_secs();
    for (method, key) in [(Method::GET, READ), (Method::PUT, WRITE)] {
        let token = sent(&keys().authorization(&method, "/t/v", None, now).unwrap());
        let end = claims(&token, key).unwrap().exp;
        assert!(end > seconds && end <= seconds + 60, "{end} from {seconds}");
    }
}

/// No token is made for a path that climbs, and none for the whole store.
#[test]
fn a_path_that_leaves_its_folder_gets_no_token() {
    for path in [
        "/t-a/vol/../../t-b/vol",
        "/t-a/vol/%2e%2e/%2E%2E/t-b",
        "/t-a/vol/.%2e/x",
        "/t-a/vol\\..\\x",
        "/",
        "//",
        "",
        "t-a/vol",
    ] {
        let made = keys().authorization(&Method::GET, path, None, SystemTime::now());
        assert!(
            matches!(made, Err(StorageError::InvalidPath(_))),
            "{path:?}"
        );
        let moved =
            keys().authorization(&Method::POST, "/t-a/vol/x", Some(path), SystemTime::now());
        assert!(
            matches!(moved, Err(StorageError::InvalidPath(_))),
            "moved from {path:?}"
        );
    }
}

/// An encoded slash is part of a name: the call and its token both name that
/// one file, and nothing above it.
#[tokio::test]
async fn an_encoded_slash_stays_in_its_name() {
    let (server, calls) = filer(200).await;
    let adapter = SeaweedFSAdapter::new(server.url())
        .with_signing_keys(keys())
        .unwrap();
    adapter.delete_file("/t-a/vol/a%2Fb").await.unwrap();
    let climbing = adapter.delete_file("/t-a/vol/..%2F..%2Ft-b").await;

    let calls = calls.lock().unwrap().clone();
    assert_eq!(calls[0].path, "/t-a/vol/a%252Fb");
    let token = calls[0].authorization.as_deref().unwrap();
    assert!(opens(token, WRITE, "DELETE", "/t-a/vol/a%2Fb"));
    assert!(!opens(token, WRITE, "DELETE", "/t-a/vol/a/b"));

    // Refused, or sent as one name in the same folder.
    match climbing {
        Err(StorageError::InvalidPath(_)) => assert_eq!(calls.len(), 1),
        _ => {
            let token = calls[1].authorization.as_deref().unwrap();
            assert!(calls[1].path.starts_with("/t-a/vol/"));
            assert!(!opens(token, WRITE, "DELETE", "/t-b"));
        }
    }
}

#[tokio::test]
async fn every_call_carries_a_token_for_itself() {
    let (server, calls) = filer(200).await;
    let adapter = SeaweedFSAdapter::new(server.url())
        .with_signing_keys(keys())
        .unwrap();
    let file = adapter.create_file("/t-a/vol/f", 0o644).await.unwrap();
    adapter.write_at(&file, 4, b"x").await.unwrap();
    adapter.write_at(&file, 0, b"x").await.unwrap();
    adapter.read_at(&file, 0, 2).await.unwrap();
    adapter.stat("/t-a/vol/f").await.unwrap();
    adapter.readdir("/t-a/vol").await.unwrap();
    adapter.list_directories("/t-a/vol").await.unwrap();
    adapter.get_usage("/t-a/vol").await.unwrap();
    adapter.create_directory("/t-a/vol/d").await.unwrap();
    adapter.set_quota("/t-a/vol", 9).await.unwrap();
    adapter.delete_file("/t-a/vol/f").await.unwrap();
    adapter.delete_directory("/t-a/vol/d").await.unwrap();

    let calls = calls.lock().unwrap().clone();
    assert!(calls.len() >= 12, "{} calls", calls.len());
    for call in &calls {
        let token = call.authorization.as_deref().unwrap_or_default();
        let key = if call.method == "GET" { READ } else { WRITE };
        let path = call.path.trim_end_matches('/');
        assert!(
            opens(token, key, &call.method, path),
            "{} {} carries no token for itself",
            call.method,
            call.path
        );
        assert!(!opens(token, key, &call.method, "/t-b/vol"));
    }
}

/// The filer checks the source of a move as well as its destination.
#[tokio::test]
async fn a_move_carries_a_token_for_both_its_names() {
    let (server, calls) = filer(204).await;
    SeaweedFSAdapter::new(server.url())
        .with_signing_keys(keys())
        .unwrap()
        .rename("/t-a/vol/from", "/t-a/vol/to")
        .await
        .unwrap();
    let call = calls.lock().unwrap()[0].clone();
    let token = call.authorization.unwrap();
    assert_eq!(
        claims(&token, WRITE).unwrap().allowed_prefixes,
        ["/t-a/vol/to", "/t-a/vol/from"]
    );
}

/// The filer answers its health path without a token, so none is made.
#[tokio::test]
async fn the_health_check_needs_no_token() {
    let (server, calls) = filer(200).await;
    SeaweedFSAdapter::new(server.url())
        .with_signing_keys(keys())
        .unwrap()
        .health_check()
        .await
        .unwrap();
    let call = calls.lock().unwrap()[0].clone();
    assert_eq!(call.path, "/healthz");
    assert_eq!(call.authorization, None);
}

#[tokio::test]
async fn without_keys_a_call_carries_no_token() {
    let (server, calls) = filer(200).await;
    let adapter = SeaweedFSAdapter::new(server.url());
    adapter.delete_file("/t-a/vol/f").await.unwrap();
    adapter.health_check().await.unwrap();
    let calls = calls.lock().unwrap().clone();
    assert!(calls.iter().all(|c| c.authorization.is_none()));
    assert_eq!(calls[1].path, "/");
}

/// The log lines written while a guard of [`Log::install`] lives.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn install(&self) -> tracing::subscriber::DefaultGuard {
        let writer = self.clone();
        tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .finish(),
        )
    }
}

#[tokio::test]
async fn no_token_or_key_is_in_a_log_or_an_error() {
    let log = Log::default();
    let _guard = log.install();
    let (server, calls) = filer(401).await;
    let mut said = vec![format!("{:?}", keys())];
    for url in [server.url(), "http://127.0.0.1:1".to_string()] {
        let adapter = SeaweedFSAdapter::new(url)
            .with_signing_keys(keys())
            .unwrap();
        said.extend([
            adapter.stat("/t/v/f").await.unwrap_err().to_string(),
            adapter.readdir("/t/v").await.unwrap_err().to_string(),
            adapter.get_usage("/t/v").await.unwrap_err().to_string(),
            adapter.delete_file("/t/v/f").await.unwrap_err().to_string(),
            adapter
                .rename("/t/v/f", "/t/v/g")
                .await
                .unwrap_err()
                .to_string(),
        ]);
    }
    let header = keys()
        .authorization(&Method::GET, "/t/v", None, SystemTime::now())
        .unwrap();
    said.push(format!("{header:?}"));
    said.push(String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned());

    let mut secrets = vec![WRITE.to_string(), READ.to_string(), sent(&header)];
    for call in calls.lock().unwrap().iter() {
        let token = call.authorization.clone().unwrap();
        secrets.push(token.trim_start_matches("Bearer ").to_string());
    }
    assert!(secrets.len() > 3);
    for secret in &secrets {
        assert!(!said.iter().any(|s| s.contains(secret.as_str())));
    }
}

#[test]
fn short_or_equal_keys_are_refused_without_naming_them() {
    let short = FilerSigningKeys::new("short-write-key".into(), READ.into()).unwrap_err();
    assert!(short.to_string().contains("write"), "{short}");
    assert!(!short.to_string().contains("short-write-key"), "{short}");
    let equal = FilerSigningKeys::new(READ.into(), READ.into()).unwrap_err();
    assert!(!equal.to_string().contains(READ), "{equal}");
}

/// A sign-in in the filer's URL is sent in the header the token needs.
#[test]
fn a_filer_url_with_a_sign_in_is_not_signed_over() {
    assert!(SeaweedFSAdapter::new("http://u:p@filer:8888")
        .with_signing_keys(keys())
        .is_err());
}

fn config(sign_calls: Option<bool>) -> SeaweedFSConfig {
    let mut config = serde_json::json!({ "filer_url": "http://filer:8888" });
    if let Some(sign) = sign_calls {
        config["sign_calls"] = sign.into();
    }
    serde_json::from_value(config).unwrap()
}

async fn vault(fields: &[(&str, &str)]) -> SecretsManager {
    let store = Arc::new(TestSecretStore::new());
    if !fields.is_empty() {
        let secret: HashMap<String, SensitiveString> = fields
            .iter()
            .map(|(k, v)| (k.to_string(), SensitiveString::new(*v)))
            .collect();
        store
            .write(SIGNING_KEYS_ENGINE, SIGNING_KEYS_PATH, secret)
            .await
            .unwrap();
    }
    SecretsManager::from_store(store, Arc::new(EventBus::new(16)))
}

/// `sign_calls` is off until it is set. Set, a node without both keys does
/// not start its file store, and never goes on unsigned.
#[tokio::test]
async fn calls_are_signed_only_when_the_node_says_so() {
    let (server, calls) = filer(200).await;
    let empty = vault(&[]).await;
    let full = vault(&[("write", WRITE), ("read", READ)]).await;

    for off in [None, Some(false)] {
        SeaweedFSAdapter::configured(server.url(), Some(&config(off)), &empty)
            .await
            .unwrap()
            .delete_file("/t/v/f")
            .await
            .unwrap();
    }
    assert!(calls
        .lock()
        .unwrap()
        .iter()
        .all(|c| c.authorization.is_none()));

    let on = config(Some(true));
    for missing in [empty, vault(&[("write", WRITE)]).await] {
        assert!(
            SeaweedFSAdapter::configured(server.url(), Some(&on), &missing)
                .await
                .is_err()
        );
    }
    SeaweedFSAdapter::configured(server.url(), Some(&on), &full)
        .await
        .unwrap()
        .delete_file("/t/v/f")
        .await
        .unwrap();
    let last = calls.lock().unwrap().last().cloned().unwrap();
    assert!(last.authorization.is_some());
}
