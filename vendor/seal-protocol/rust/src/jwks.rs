// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: MIT
//! The SEAL issuer's published keys, by `kid` (RFC Appendix G.4, check 1).

use std::collections::HashMap;
use std::future::Future;
use std::sync::RwLock;

use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::DecodingKey;

/// How long a receiver waits between two refreshes for an unknown `kid`.
pub const REFRESH_INTERVAL_SECONDS: i64 = 30;

/// Where a verifier finds the issuer's key named by a token's `kid`.
pub trait IssuerKeys: Send + Sync {
    fn key(&self, kid: &str) -> Option<DecodingKey>;
}

/// Why a JWKS document was not taken.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JwksError {
    #[error("the JWKS is not a JWK set: {0}")]
    Malformed(String),
    #[error("the JWKS could not be fetched: {0}")]
    Fetch(String),
}

#[derive(Default)]
struct State {
    keys: HashMap<String, DecodingKey>,
    last_refresh: Option<i64>,
}

/// The issuer's JWKS, held by `kid`. A `kid` the cache does not know is
/// fetched again at most once per [`REFRESH_INTERVAL_SECONDS`]; a key that
/// names no `kid` is never used.
#[derive(Default)]
pub struct JwksCache {
    state: RwLock<State>,
}

fn parse(document: &[u8]) -> Result<HashMap<String, DecodingKey>, JwksError> {
    let set: JwkSet =
        serde_json::from_slice(document).map_err(|e| JwksError::Malformed(e.to_string()))?;
    let mut keys = HashMap::new();
    for jwk in &set.keys {
        let Some(kid) = jwk.common.key_id.clone() else {
            continue;
        };
        let key = DecodingKey::from_jwk(jwk).map_err(|e| JwksError::Malformed(e.to_string()))?;
        keys.insert(kid, key);
    }
    Ok(keys)
}

impl JwksCache {
    /// A cache holding `document`, as fetched at `now`.
    pub fn from_document(document: &[u8], now: i64) -> Result<Self, JwksError> {
        let cache = Self::default();
        cache.replace(document, now)?;
        Ok(cache)
    }

    /// Replace the keys with `document`'s, fetched at `now`.
    pub fn replace(&self, document: &[u8], now: i64) -> Result<(), JwksError> {
        let keys = parse(document)?;
        let mut state = self.state.write().expect("the JWKS lock");
        state.keys = keys;
        state.last_refresh = Some(now);
        Ok(())
    }

    /// Whether `kid` is unknown and a refresh is allowed at `now`.
    pub fn should_refresh(&self, kid: &str, now: i64) -> bool {
        let state = self.state.read().expect("the JWKS lock");
        !state.keys.contains_key(kid)
            && state
                .last_refresh
                .is_none_or(|last| now - last >= REFRESH_INTERVAL_SECONDS)
    }

    /// Make sure `kid` is known if it can be: when it is not and a refresh
    /// is allowed, fetch the JWKS once with `fetch` and take it. Answers
    /// whether `kid` is known afterwards.
    pub async fn ensure<F, Fut>(&self, kid: &str, now: i64, fetch: F) -> Result<bool, JwksError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Vec<u8>, String>>,
    {
        if self.should_refresh(kid, now) {
            {
                // Taken before the fetch, so concurrent unknown kids wait
                // the interval rather than each fetching.
                let mut state = self.state.write().expect("the JWKS lock");
                state.last_refresh = Some(now);
            }
            let document = fetch().await.map_err(JwksError::Fetch)?;
            self.replace(&document, now)?;
        }
        Ok(self.key(kid).is_some())
    }
}

impl IssuerKeys for JwksCache {
    fn key(&self, kid: &str) -> Option<DecodingKey> {
        self.state
            .read()
            .expect("the JWKS lock")
            .keys
            .get(kid)
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwks(kid: &str) -> Vec<u8> {
        // A 512-bit modulus is enough to parse; no signature is checked here.
        serde_json::to_vec(&serde_json::json!({"keys": [{
            "kty": "RSA", "alg": "RS256", "use": "sig", "kid": kid,
            "n": "sXchDaQebHnPiGvyDOAT4saGEUetSyo9MKLOoWFsueri23bOdgWp4Dy1WlUzewbgBHod5pcM9H95GQRV3JDXboIRROSBigeC5yjU1hGzHHyXss8UDprecbAYxknTcQkhslANGRUZmdTOQ5qTRsLAt6BTYuyvVRdhS8exSZEy_c4gs_7svlJJQ4H9_NxsiIoLwAEk7-Q3UXERGYw_75IDrGA84-lA_-Ct4eTlXHBIY2EaV7t7LjJaynVJCpkv4LKjTTAumiGUIuQhrNhZLuF_RJLqHpM2kgWFLU7-VTdL1VbC2tejvcI2BlMkEpk1BzBZI0KQB0GaDWFLN-aEAw3vRw",
            "e": "AQAB"
        }]}))
        .unwrap()
    }

    #[tokio::test]
    async fn an_unknown_kid_is_fetched_once_per_interval() {
        let cache = JwksCache::from_document(&jwks("a"), 0).unwrap();
        assert!(cache.key("a").is_some());
        let fetches = std::sync::atomic::AtomicUsize::new(0);
        let fetch = || async {
            fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(jwks("a"))
        };
        // Within 30 s of the last fetch: no fetch.
        assert!(!cache.ensure("b", 10, fetch).await.unwrap());
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 0);
        // After: one fetch, then none again for 30 s.
        assert!(!cache.ensure("b", 30, fetch).await.unwrap());
        assert!(!cache.ensure("b", 59, fetch).await.unwrap());
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 1);
        // A rotated key is found on the next allowed refresh.
        let rotated = || async { Ok(jwks("b")) };
        assert!(cache.ensure("b", 60, rotated).await.unwrap());
    }
}
