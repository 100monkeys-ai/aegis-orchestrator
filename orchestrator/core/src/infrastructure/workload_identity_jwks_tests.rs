// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The issuer key cache and the guarded JWKS fetch (AEGIS ADR-164 W3, W4).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

pub(crate) const RSA_N: &str = "mWtpvUNARl-B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfxHfOe50KqxX6AJzvHIaEWyOPM_J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQnrY2A_L1GaVWx2rDjZqtldjJiuOI6CdsDT-GF-Twd1O4H2OMhYk6iATQqGzJQxKndHEMdQqFa2NhDpuyEl9xhcUUVUboQR0-a8hfdoNTqhedK2ImTQ0JDFwt5e1c_XCLTj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ__4kPyI0ik5AZAOZ0o2RSEZn0GeiW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQ";

fn rsa_jwk(kid: &str) -> Value {
    json!({ "kty": "RSA", "kid": kid, "alg": "RS256", "use": "sig", "n": RSA_N, "e": "AQAB" })
}

/// A JWKS source serving a document a test changes, counting fetches.
struct FakeSource {
    doc: parking_lot::Mutex<Result<Value, JwksFetchError>>,
    fetches: AtomicUsize,
}

impl FakeSource {
    fn new(keys: Vec<Value>) -> Arc<Self> {
        Arc::new(Self {
            doc: parking_lot::Mutex::new(Ok(json!({ "keys": keys }))),
            fetches: AtomicUsize::new(0),
        })
    }
    fn serve(&self, keys: Vec<Value>) {
        *self.doc.lock() = Ok(json!({ "keys": keys }));
    }
    fn fail(&self) {
        *self.doc.lock() = Err(JwksFetchError::Status(502));
    }
    fn fetches(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl JwksSource for FakeSource {
    async fn fetch(&self, _url: &str) -> Result<Vec<u8>, JwksFetchError> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        self.doc
            .lock()
            .clone()
            .map(|d| serde_json::to_vec(&d).unwrap())
    }
}

/// A clock a test moves by hand.
struct ManualClock {
    base: Instant,
    offset_ms: AtomicU64,
}

impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            base: Instant::now(),
            offset_ms: AtomicU64::new(0),
        })
    }
    fn advance(&self, by: Duration) {
        self.offset_ms
            .fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }
    fn clock(self: &Arc<Self>) -> Clock {
        let me = self.clone();
        Arc::new(move || me.base + Duration::from_millis(me.offset_ms.load(Ordering::SeqCst)))
    }
}

const URL: &str = "https://issuer.example/jwks";

fn found(l: &KeyLookup) -> bool {
    matches!(l, KeyLookup::Found(_))
}

#[tokio::test]
async fn an_unknown_kid_refreshes_the_keys_once_per_interval() {
    let source = FakeSource::new(vec![rsa_jwk("a")]);
    let clock = ManualClock::new();
    let cache = IssuerKeyCache::new(source.clone()).with_clock(clock.clock());
    let issuer = Uuid::new_v4();

    assert!(found(&cache.key(issuer, URL, "a").await));
    assert_eq!(source.fetches(), 1);
    assert!(found(&cache.key(issuer, URL, "a").await));
    assert_eq!(source.fetches(), 1, "a cached key is not fetched again");

    // The issuer rotates in "b": the first token naming it refreshes.
    clock.advance(Duration::from_secs(31));
    source.serve(vec![rsa_jwk("a"), rsa_jwk("b")]);
    assert!(found(&cache.key(issuer, URL, "b").await));
    assert_eq!(source.fetches(), 2);

    // A kid the issuer doesn't publish refreshes at most once per 30 s.
    clock.advance(Duration::from_secs(31));
    assert!(matches!(
        cache.key(issuer, URL, "nope").await,
        KeyLookup::Unknown
    ));
    assert_eq!(source.fetches(), 3);
    for _ in 0..5 {
        assert!(matches!(
            cache.key(issuer, URL, "nope-2").await,
            KeyLookup::Unknown
        ));
    }
    assert_eq!(source.fetches(), 3, "no second refresh within 30 s");
}

#[tokio::test]
async fn a_key_the_issuer_removed_is_refused_after_the_next_refresh() {
    let source = FakeSource::new(vec![rsa_jwk("old"), rsa_jwk("new")]);
    let clock = ManualClock::new();
    let cache = IssuerKeyCache::new(source.clone()).with_clock(clock.clock());
    let issuer = Uuid::new_v4();
    assert!(found(&cache.key(issuer, URL, "old").await));

    source.serve(vec![rsa_jwk("new")]);
    clock.advance(Duration::from_secs(301));
    assert!(
        matches!(cache.key(issuer, URL, "old").await, KeyLookup::Unknown),
        "a key absent after a successful refresh is refused"
    );
    assert!(found(&cache.key(issuer, URL, "new").await));
}

#[tokio::test]
async fn stale_keys_serve_for_an_hour_only_while_refreshes_fail() {
    let source = FakeSource::new(vec![rsa_jwk("a")]);
    let clock = ManualClock::new();
    let cache = IssuerKeyCache::new(source.clone()).with_clock(clock.clock());
    let issuer = Uuid::new_v4();
    assert!(found(&cache.key(issuer, URL, "a").await));

    source.fail();
    clock.advance(Duration::from_secs(301));
    assert!(
        found(&cache.key(issuer, URL, "a").await),
        "stale within the hour"
    );
    assert!(
        matches!(cache.key(issuer, URL, "b").await, KeyLookup::Unavailable(_)),
        "an unknown kid while refreshes fail can't be judged"
    );
    clock.advance(Duration::from_secs(3300));
    assert!(
        matches!(cache.key(issuer, URL, "a").await, KeyLookup::Unavailable(_)),
        "past an hour, stale keys are not used"
    );

    // An issuer whose keys were never fetched is unavailable, not unknown.
    let never = Uuid::new_v4();
    assert!(matches!(
        cache.key(never, URL, "a").await,
        KeyLookup::Unavailable(_)
    ));
}

#[test]
fn a_jwks_yields_at_most_twenty_rsa_or_p256_signing_keys() {
    let mut keys: Vec<Value> = vec![
        json!({ "kty": "oct", "kid": "hmac", "k": "c2VjcmV0" }),
        json!({ "kty": "EC", "kid": "p384", "crv": "P-384",
                "x": "AAAA", "y": "AAAA" }),
        json!({ "kty": "RSA", "kid": "enc", "use": "enc", "n": RSA_N, "e": "AQAB" }),
        json!({ "kty": "RSA", "n": RSA_N, "e": "AQAB" }),
        json!({ "kty": "EC", "kid": "es", "crv": "P-256", "alg": "ES256",
                "x": "f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU",
                "y": "x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0" }),
    ];
    keys.extend((0..30).map(|i| rsa_jwk(&format!("k{i}"))));
    let parsed = parse_jwks(&serde_json::to_vec(&json!({ "keys": keys })).unwrap()).unwrap();
    let kids: Vec<&str> = parsed.iter().map(|k| k.kid.as_str()).collect();
    assert_eq!(kids.first(), Some(&"es"), "{kids:?}");
    assert_eq!(
        parsed.len(),
        1 + 15,
        "the first 20 entries are read: {kids:?}"
    );
    assert_eq!(parsed[0].key_type, IssuerKeyType::EcP256);
    assert!(parsed[0].verifies("ES256") && !parsed[0].verifies("RS256"));
    assert!(parsed[1].verifies("RS256") && !parsed[1].verifies("HS256"));
}

#[test]
fn only_public_addresses_are_public() {
    for private in [
        "127.0.0.1",
        "10.1.2.3",
        "172.20.0.1",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "0.0.0.0",
        "::1",
        "fd00::1",
        "fe80::1",
        "::ffff:10.0.0.1",
        "::10.0.0.1",
    ] {
        assert!(!is_public_address(private.parse().unwrap()), "{private}");
    }
    for public in ["8.8.8.8", "140.82.112.3", "2606:4700::1111"] {
        assert!(is_public_address(public.parse().unwrap()), "{public}");
    }
}

#[tokio::test]
async fn the_production_fetch_refuses_loopback_private_and_plain_http() {
    let fetcher = GuardedJwksFetcher::new();
    for (url, ip) in [
        ("https://127.0.0.1:9/jwks", "127.0.0.1"),
        ("https://10.0.0.7/jwks", "10.0.0.7"),
        ("https://[fd00::7]/jwks", "fd00::7"),
        ("https://169.254.169.254/latest", "169.254.169.254"),
    ] {
        assert_eq!(
            fetcher.fetch(url).await,
            Err(JwksFetchError::AddressRefused(ip.parse().unwrap())),
            "{url}"
        );
    }
    // A name resolving to loopback is refused after resolution.
    assert!(
        matches!(
            fetcher.fetch("https://localhost:9/jwks").await,
            Err(JwksFetchError::AddressRefused(ip)) if ip.is_loopback()
        ),
        "localhost"
    );
    assert_eq!(
        fetcher.fetch("http://issuer.example/jwks").await,
        Err(JwksFetchError::NotHttps)
    );
}

/// Serve `response` (a whole HTTP/1.1 answer) to every request, over TLS
/// with a throwaway certificate for `localhost`. The port and the
/// certificate.
async fn serve_tls(response: Vec<u8>) -> (u16, reqwest::Certificate) {
    use tokio_rustls::rustls;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let generated =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).expect("certificate");
    let cert = generated.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        generated.signing_key.serialize_der(),
    ));
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            let response = response.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let mut seen = Vec::new();
                let mut buf = [0u8; 1024];
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = tls.write_all(&response).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    let root = reqwest::Certificate::from_pem(generated.cert.pem().as_bytes()).unwrap();
    (port, root)
}

fn answer(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn loopback_fetcher(root: reqwest::Certificate) -> GuardedJwksFetcher {
    GuardedJwksFetcher::new()
        .with_address_policy(Arc::new(|ip: IpAddr| ip.is_loopback()))
        .with_root_certificate(root)
}

#[tokio::test]
async fn a_fake_issuer_on_loopback_is_fetched_when_the_test_allows_loopback() {
    let doc = serde_json::to_vec(&json!({ "keys": [rsa_jwk("a")] })).unwrap();
    let (port, root) =
        serve_tls(answer("200 OK", "Content-Type: application/json\r\n", &doc)).await;
    let body = loopback_fetcher(root)
        .fetch(&format!("https://localhost:{port}/jwks"))
        .await
        .expect("the fake issuer's keys");
    assert_eq!(parse_jwks(&body).unwrap()[0].kid, "a");
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let (port, root) = serve_tls(answer(
        "302 Found",
        "Location: https://169.254.169.254/latest/meta-data\r\n",
        b"",
    ))
    .await;
    assert_eq!(
        loopback_fetcher(root)
            .fetch(&format!("https://localhost:{port}/jwks"))
            .await,
        Err(JwksFetchError::Redirected(302))
    );
}

#[tokio::test]
async fn a_body_over_64_kib_is_refused() {
    let big = vec![b' '; JWKS_MAX_BODY_BYTES + 1];
    let (port, root) = serve_tls(answer("200 OK", "", &big)).await;
    assert_eq!(
        loopback_fetcher(root)
            .fetch(&format!("https://localhost:{port}/jwks"))
            .await,
        Err(JwksFetchError::TooLarge)
    );
}
