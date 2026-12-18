// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A trusted issuer's published keys (AEGIS ADR-164 W3, W4)
//!
//! An issuer's JWKS URL is tenant data that core fetches, so the fetch is
//! guarded against server-side request forgery ([`GuardedJwksFetcher`]):
//!
//! - https only, and no redirect is followed;
//! - every address the host resolves to must be public (no loopback,
//!   private, link-local, CGNAT or unique-local range), checked after DNS
//!   resolution, and the connection is pinned to the addresses checked;
//! - 5 s to connect, 8 s for the request, a body of at most 64 KiB, and at
//!   most 20 keys read.
//!
//! Keys are cached per issuer ([`IssuerKeyCache`]) for 300 s. An unknown
//! `kid` refreshes the issuer's keys, at most once per 30 s. A key absent
//! after a successful refresh is refused. When a refresh fails, the keys
//! last fetched are used for up to 3600 s after they were fetched.
//!
//! Only RS256 (an RSA key) and ES256 (a P-256 key) are read; a symmetric
//! key, another curve or an encryption key is skipped.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, KeyAlgorithm, PublicKeyUse};
use jsonwebtoken::DecodingKey;
use uuid::Uuid;

/// How long fetched keys are used before they are fetched again.
pub const JWKS_CACHE_TTL: Duration = Duration::from_secs(300);
/// The least time between two fetches of one issuer's keys.
pub const JWKS_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// How long after they were fetched keys are used while refreshes fail.
pub const JWKS_MAX_STALENESS: Duration = Duration::from_secs(3600);
pub const JWKS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const JWKS_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
pub const JWKS_MAX_BODY_BYTES: usize = 64 * 1024;
pub const JWKS_MAX_KEYS: usize = 20;

/// Why an issuer's keys could not be fetched.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JwksFetchError {
    #[error("the JWKS URL is not an https URL with a host")]
    NotHttps,
    #[error("the JWKS host could not be resolved: {0}")]
    Unresolvable(String),
    #[error("the JWKS host resolves to {0}, which is not a public address")]
    AddressRefused(IpAddr),
    #[error("the JWKS URL answered a redirect ({0}), which is not followed")]
    Redirected(u16),
    #[error("the JWKS URL answered HTTP {0}")]
    Status(u16),
    #[error("the JWKS is larger than {JWKS_MAX_BODY_BYTES} bytes")]
    TooLarge,
    #[error("the JWKS fetch failed: {0}")]
    Transport(String),
    #[error("the JWKS is malformed: {0}")]
    Malformed(String),
}

/// Fetches the raw JWKS document at a URL.
#[async_trait]
pub trait JwksSource: Send + Sync {
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, JwksFetchError>;
}

/// Whether the fetch may connect to an address.
pub type AddressPolicy = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// Whether `ip` is a public address: none of loopback, private, link-local,
/// CGNAT, unique-local, unspecified, broadcast, multicast, documentation or
/// otherwise reserved. An IPv4-mapped IPv6 address is judged as IPv4.
pub fn is_public_address(ip: IpAddr) -> bool {
    match crate::domain::client_address::canonical(ip) {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..=127).contains(&b)) // CGNAT 100.64.0.0/10
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 198 && (b == 18 || b == 19)) // benchmarking
        || a >= 240) // reserved
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let first = ip.segments()[0];
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || (first & 0xfe00) == 0xfc00 // unique-local fc00::/7
        || (first & 0xffc0) == 0xfe80 // link-local fe80::/10
        || (first & 0xffc0) == 0xfec0 // site-local fec0::/10
        || (first == 0x2001 && ip.segments()[1] == 0x0db8) // documentation
        || first == 0x0064 // NAT64 64:ff9b::/96 and 64:ff9b:1::/48
        || first == 0x0100 // discard-only 100::/64
        // `::/96`, the deprecated IPv4-compatible range, which can carry a
        // private IPv4 address.
        || ip.segments()[..6].iter().all(|s| *s == 0))
}

/// The production fetch, guarded as this module's header describes.
pub struct GuardedJwksFetcher {
    allow: AddressPolicy,
    extra_root: Option<reqwest::Certificate>,
}

impl Default for GuardedJwksFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl GuardedJwksFetcher {
    /// A fetcher that connects to public addresses only.
    pub fn new() -> Self {
        Self {
            allow: Arc::new(is_public_address),
            extra_root: None,
        }
    }

    /// The same fetcher deciding addresses by `allow` instead: a test
    /// reaches a loopback fake issuer through this.
    pub fn with_address_policy(mut self, allow: AddressPolicy) -> Self {
        self.allow = allow;
        self
    }

    /// Also trust `root` for TLS: a test's throwaway certificate.
    pub fn with_root_certificate(mut self, root: reqwest::Certificate) -> Self {
        self.extra_root = Some(root);
        self
    }

    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, JwksFetchError> {
        let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
            Ok(ip) => vec![SocketAddr::new(ip, port)],
            Err(_) => tokio::net::lookup_host((host, port))
                .await
                .map_err(|e| JwksFetchError::Unresolvable(e.to_string()))?
                .collect(),
        };
        if addrs.is_empty() {
            return Err(JwksFetchError::Unresolvable("no address".to_string()));
        }
        if let Some(refused) = addrs.iter().find(|a| !(self.allow)(a.ip())) {
            return Err(JwksFetchError::AddressRefused(refused.ip()));
        }
        Ok(addrs)
    }
}

#[async_trait]
impl JwksSource for GuardedJwksFetcher {
    async fn fetch(&self, raw_url: &str) -> Result<Vec<u8>, JwksFetchError> {
        let url = url::Url::parse(raw_url).map_err(|_| JwksFetchError::NotHttps)?;
        if url.scheme() != "https" {
            return Err(JwksFetchError::NotHttps);
        }
        let host = match url.host() {
            Some(url::Host::Domain(d)) => d.to_string(),
            Some(url::Host::Ipv4(v4)) => v4.to_string(),
            Some(url::Host::Ipv6(v6)) => v6.to_string(),
            None => return Err(JwksFetchError::NotHttps),
        };
        let port = url.port_or_known_default().unwrap_or(443);
        let addrs = self.resolve(&host, port).await?;

        let mut builder = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(JWKS_CONNECT_TIMEOUT)
            .timeout(JWKS_REQUEST_TIMEOUT);
        if host.parse::<IpAddr>().is_err() {
            // Pinned: the connection goes to the addresses just checked,
            // never to a second, different answer from DNS.
            builder = builder.resolve_to_addrs(&host, &addrs);
        }
        if let Some(root) = &self.extra_root {
            builder = builder.add_root_certificate(root.clone());
        }
        let client = builder
            .build()
            .map_err(|e| JwksFetchError::Transport(e.to_string()))?;
        let mut response = client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|e| JwksFetchError::Transport(e.without_url().to_string()))?;
        let status = response.status();
        if status.is_redirection() {
            return Err(JwksFetchError::Redirected(status.as_u16()));
        }
        if !status.is_success() {
            return Err(JwksFetchError::Status(status.as_u16()));
        }
        if response
            .content_length()
            .is_some_and(|n| n > JWKS_MAX_BODY_BYTES as u64)
        {
            return Err(JwksFetchError::TooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| JwksFetchError::Transport(e.without_url().to_string()))?
        {
            if body.len() + chunk.len() > JWKS_MAX_BODY_BYTES {
                return Err(JwksFetchError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

/// The type of a usable key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssuerKeyType {
    Rsa,
    EcP256,
}

impl IssuerKeyType {
    /// The one algorithm a key of this type verifies.
    pub fn algorithm(&self) -> &'static str {
        match self {
            Self::Rsa => "RS256",
            Self::EcP256 => "ES256",
        }
    }
}

/// One usable verification key of an issuer.
#[derive(Clone)]
pub struct IssuerKey {
    pub kid: String,
    /// The JWK's own `alg`, if it names one.
    pub alg: Option<String>,
    pub key_type: IssuerKeyType,
    pub key: DecodingKey,
}

impl std::fmt::Debug for IssuerKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuerKey")
            .field("kid", &self.kid)
            .field("alg", &self.alg)
            .field("key_type", &self.key_type)
            .finish()
    }
}

impl IssuerKey {
    /// Whether this key verifies a token signed `alg`: the JWK's own `alg`
    /// when it names one, else its key type's.
    pub fn verifies(&self, alg: &str) -> bool {
        match &self.alg {
            Some(own) => own == alg && self.key_type.algorithm() == alg,
            None => self.key_type.algorithm() == alg,
        }
    }
}

fn key_algorithm_name(alg: KeyAlgorithm) -> Option<String> {
    match alg {
        KeyAlgorithm::RS256 => Some("RS256".to_string()),
        KeyAlgorithm::ES256 => Some("ES256".to_string()),
        other => Some(format!("{other:?}")),
    }
}

/// Read a JWKS: at most [`JWKS_MAX_KEYS`] entries, keeping each RSA or
/// P-256 signing key with a `kid`; every other entry is skipped.
pub fn parse_jwks(bytes: &[u8]) -> Result<Vec<IssuerKey>, JwksFetchError> {
    let doc: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| JwksFetchError::Malformed(e.to_string()))?;
    let entries = doc
        .get("keys")
        .and_then(|k| k.as_array())
        .ok_or_else(|| JwksFetchError::Malformed("no `keys` array".to_string()))?;
    let mut keys = Vec::new();
    for entry in entries.iter().take(JWKS_MAX_KEYS) {
        let Ok(jwk) = serde_json::from_value::<Jwk>(entry.clone()) else {
            continue;
        };
        let Some(kid) = jwk.common.key_id.clone().filter(|k| !k.is_empty()) else {
            continue;
        };
        if matches!(jwk.common.public_key_use, Some(PublicKeyUse::Encryption)) {
            continue;
        }
        let key_type = match &jwk.algorithm {
            AlgorithmParameters::RSA(_) => IssuerKeyType::Rsa,
            AlgorithmParameters::EllipticCurve(p) if p.curve == EllipticCurve::P256 => {
                IssuerKeyType::EcP256
            }
            _ => continue,
        };
        let Ok(key) = DecodingKey::from_jwk(&jwk) else {
            continue;
        };
        keys.push(IssuerKey {
            kid,
            alg: jwk.common.key_algorithm.and_then(key_algorithm_name),
            key_type,
            key,
        });
    }
    Ok(keys)
}

/// The answer of a key lookup.
#[derive(Debug, Clone)]
pub enum KeyLookup {
    Found(IssuerKey),
    /// The issuer doesn't publish this `kid`: refused.
    Unknown,
    /// The keys could not be had; why, for the log.
    Unavailable(String),
}

/// When "now" is: the monotonic clock, or a test's.
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

#[derive(Default)]
struct CacheEntry {
    jwks_url: String,
    keys: Vec<IssuerKey>,
    fetched_at: Option<Instant>,
    last_attempt: Option<Instant>,
    last_failed: bool,
}

impl CacheEntry {
    fn find(&self, kid: &str) -> Option<IssuerKey> {
        self.keys.iter().find(|k| k.kid == kid).cloned()
    }
}

/// Each issuer's keys, fetched through a [`JwksSource`] and cached as this
/// module's header describes.
pub struct IssuerKeyCache {
    source: Arc<dyn JwksSource>,
    clock: Clock,
    entries: parking_lot::Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<CacheEntry>>>>,
}

impl IssuerKeyCache {
    pub fn new(source: Arc<dyn JwksSource>) -> Self {
        Self {
            source,
            clock: Arc::new(Instant::now),
            entries: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    /// The same cache reading time from `clock`.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    fn entry(&self, issuer_id: Uuid) -> Arc<tokio::sync::Mutex<CacheEntry>> {
        self.entries.lock().entry(issuer_id).or_default().clone()
    }

    /// The key `kid` of the issuer `issuer_id`, whose keys are at
    /// `jwks_url`.
    pub async fn key(&self, issuer_id: Uuid, jwks_url: &str, kid: &str) -> KeyLookup {
        let entry = self.entry(issuer_id);
        let mut e = entry.lock().await;
        if e.jwks_url != jwks_url {
            // The issuer was put with another URL: nothing cached is its.
            *e = CacheEntry {
                jwks_url: jwks_url.to_string(),
                ..CacheEntry::default()
            };
        }
        let now = (self.clock)();
        let age = |t: Instant| now.saturating_duration_since(t);
        let fresh = e.fetched_at.is_some_and(|t| age(t) < JWKS_CACHE_TTL);
        if fresh {
            if let Some(key) = e.find(kid) {
                return KeyLookup::Found(key);
            }
        }
        let may_refresh = e
            .last_attempt
            .is_none_or(|t| age(t) >= JWKS_REFRESH_INTERVAL);
        if may_refresh {
            e.last_attempt = Some(now);
            let fetched = match self.source.fetch(jwks_url).await {
                Ok(bytes) => parse_jwks(&bytes),
                Err(err) => Err(err),
            };
            match fetched {
                Ok(keys) => {
                    e.keys = keys;
                    e.fetched_at = Some(now);
                    e.last_failed = false;
                    return e.find(kid).map_or(KeyLookup::Unknown, KeyLookup::Found);
                }
                Err(err) => {
                    tracing::warn!(
                        issuer_id = %issuer_id,
                        error = %err,
                        "a trusted issuer's keys could not be fetched"
                    );
                    e.last_failed = true;
                    return self.stale(&e, kid, now, err.to_string());
                }
            }
        }
        // No refresh is allowed yet. When the last one succeeded, its keys
        // are the issuer's: a kid they lack is unknown.
        if !e.last_failed && e.fetched_at.is_some() {
            return e.find(kid).map_or(KeyLookup::Unknown, KeyLookup::Found);
        }
        self.stale(&e, kid, now, "the last fetch failed".to_string())
    }

    /// The answer from keys kept past their life because a refresh failed.
    fn stale(&self, e: &CacheEntry, kid: &str, now: Instant, why: String) -> KeyLookup {
        let usable = e
            .fetched_at
            .is_some_and(|t| now.saturating_duration_since(t) <= JWKS_MAX_STALENESS);
        match (usable, e.find(kid)) {
            (true, Some(key)) => KeyLookup::Found(key),
            _ => KeyLookup::Unavailable(why),
        }
    }
}

#[cfg(test)]
#[path = "workload_identity_jwks_tests.rs"]
mod tests;
