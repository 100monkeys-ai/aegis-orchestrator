// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! zaru ITEM-1553: SEAL tokens signed by a key OpenBao holds.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use jsonwebtoken::{EncodingKey, Validation};
use serde_json::{json, Value};

use super::*;
use crate::infrastructure::seal::envelope::ContextClaims;
use crate::infrastructure::seal::key_statement::{
    KEY_STATEMENT_LIFETIME_SECONDS, KEY_STATEMENT_MEMBER, KEY_STATEMENT_RENEWAL_SECONDS,
};

const ISSUER: &str = "https://api.example.test";
const NOW: i64 = 1_800_000_000;

/// The pair the stand-in for OpenBao holds. The environment's key is another.
const VAULT_PEM: &str = include_str!("../../../tests/fixtures/seal-test-rsa.pem");
const VAULT_PUBLIC_PEM: &str = include_str!("../../../tests/fixtures/seal-test-rsa.pub.pem");

fn environment_pem() -> String {
    crate::infrastructure::edge::command_seal::tests::pem()
}

#[derive(Clone, Copy)]
pub(crate) enum Vault {
    Signs,
    /// It refuses the first request and signs from the second on.
    RefusesOnce,
    /// RSASSA-PSS, which OpenBao uses for an RSA key unless told otherwise.
    SignsWithPss,
    /// It names another version of the key.
    AnswersAsVersion(u64),
    Refuses,
    NeverAnswers,
}

/// OpenBao's Transit, over an RSA key held here.
pub(crate) struct StandIn {
    public_pem: &'static str,
    now: Mutex<Vault>,
    asked: AtomicUsize,
}

impl StandIn {
    pub(crate) fn that(vault: Vault) -> Arc<Self> {
        Arc::new(Self {
            public_pem: VAULT_PUBLIC_PEM,
            now: Mutex::new(vault),
            asked: AtomicUsize::new(0),
        })
    }

    pub(crate) fn becomes(&self, vault: Vault) {
        *self.now.lock().unwrap() = vault;
        self.asked.store(0, Ordering::SeqCst);
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

/// Transit's answer: the signature in padded base64 behind its prefix.
fn transit_signature(version: u64, data: &[u8], algorithm: Algorithm) -> String {
    let key = EncodingKey::from_rsa_pem(VAULT_PEM.as_bytes()).unwrap();
    let signature = jsonwebtoken::crypto::sign(data, &key, algorithm).unwrap();
    let signature = STANDARD.encode(URL_SAFE_NO_PAD.decode(signature).unwrap());
    format!("vault:v{version}:{signature}")
}

#[async_trait]
impl SealTransit for StandIn {
    async fn rsa_public_key(&self, key: &str, version: u64) -> Result<String, String> {
        assert_eq!((key, version), (SEAL_TRANSIT_KEY, SEAL_TRANSIT_KEY_VERSION));
        Ok(self.public_pem.to_string())
    }

    async fn rs256_sign(&self, key: &str, version: u64, data: &[u8]) -> Result<String, String> {
        assert_eq!((key, version), (SEAL_TRANSIT_KEY, SEAL_TRANSIT_KEY_VERSION));
        let earlier = self.asked.fetch_add(1, Ordering::SeqCst);
        let vault = *self.now.lock().unwrap();
        match vault {
            Vault::RefusesOnce if earlier == 0 => Err("connection reset".to_string()),
            Vault::Signs | Vault::RefusesOnce => {
                Ok(transit_signature(version, data, Algorithm::RS256))
            }
            Vault::SignsWithPss => Ok(transit_signature(version, data, Algorithm::PS256)),
            Vault::AnswersAsVersion(other) => {
                Ok(transit_signature(other, data, Algorithm::RS256))
            }
            Vault::Refuses => Err("permission denied".to_string()),
            Vault::NeverAnswers => std::future::pending().await,
        }
    }
}

fn seal(step: Option<SealVaultKey>) -> SealConfig {
    SealConfig {
        vault_key: step,
        ..Default::default()
    }
}

/// What the environment holds at `step`.
fn environment(step: Option<SealVaultKey>) -> EnvironmentKeys {
    EnvironmentKeys {
        current: (step != Some(SealVaultKey::Only)).then(environment_pem),
        ..Default::default()
    }
}

pub(crate) async fn opened(
    step: Option<SealVaultKey>,
    vault: &Arc<StandIn>,
) -> Result<SecurityTokenIssuer> {
    let vault: Arc<dyn SealTransit> = vault.clone();
    open_issuer(&seal(step), ISSUER, &environment(step), Some(vault)).await
}

fn refusal(opened: Result<SecurityTokenIssuer>) -> String {
    match opened {
        Ok(_) => panic!("an issuer was opened"),
        Err(e) => format!("{e:#}"),
    }
}

fn kid_of(pem: &str) -> String {
    let issuer = SecurityTokenIssuer::new(pem, ISSUER, &SealConfig::default()).unwrap();
    issuer.kid().to_string()
}

fn published(issuer: &SecurityTokenIssuer) -> BTreeSet<String> {
    issuer.jwks()["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key["kid"].as_str().unwrap().to_string())
        .collect()
}

fn claims() -> ContextClaims {
    ContextClaims {
        sub: "agent-1".to_string(),
        security_context: "test".to_string(),
        iss: None,
        aud: None,
        exp: None,
        iat: None,
        nbf: None,
        jti: None,
        scp: "test".to_string(),
        wid: String::new(),
        exec_id: "exec-1".to_string(),
        tenant_id: None,
        task_summary: None,
    }
}

/// Whether `token` verifies as a receiver checks it: RS256, with the key its
/// `kid` names in `jwks`.
fn verifies(token: &str, jwks: &Value) -> bool {
    let keys: jsonwebtoken::jwk::JwkSet = serde_json::from_value(jwks.clone()).unwrap();
    let kid = jsonwebtoken::decode_header(token).unwrap().kid.unwrap();
    let Some(key) = keys.find(&kid) else {
        return false;
    };
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_issuer(&[ISSUER]);
    validation.set_audience(&["aegis-agents"]);
    jsonwebtoken::decode::<ContextClaims>(token, &DecodingKey::from_jwk(key).unwrap(), &validation)
        .is_ok()
}

#[tokio::test]
async fn a_token_signed_in_the_vault_verifies_with_the_published_key() {
    let vault = StandIn::that(Vault::Signs);
    let issuer = opened(Some(SealVaultKey::Only), &vault).await.unwrap();

    let token = issuer.issue(&mut claims()).await.unwrap();

    assert_eq!(
        jsonwebtoken::decode_header(&token).unwrap().kid.as_deref(),
        Some(issuer.kid())
    );
    assert!(verifies(&token, &issuer.jwks()));
}

/// The vault's key is published as the same key would be from a PEM file: by
/// the same thumbprint and in the same members.
#[tokio::test]
async fn the_vaults_key_is_published_as_a_local_key_is() {
    let vault = StandIn::that(Vault::Signs);
    let issuer = opened(Some(SealVaultKey::Only), &vault).await.unwrap();
    let local = SecurityTokenIssuer::new(VAULT_PEM, ISSUER, &SealConfig::default()).unwrap();
    assert_eq!(issuer.jwks(), local.jwks());
}

#[tokio::test]
async fn each_step_signs_and_publishes_as_it_says() {
    let (old, new) = (kid_of(&environment_pem()), kid_of(VAULT_PEM));
    assert_ne!(old, new);
    for (step, signs, publishes, states) in [
        (None, &old, vec![&old], &old),
        (
            Some(SealVaultKey::Announced),
            &old,
            vec![&old, &new],
            &old,
        ),
        (Some(SealVaultKey::Signing), &new, vec![&old, &new], &old),
        (Some(SealVaultKey::Only), &new, vec![&new], &new),
    ] {
        let vault = StandIn::that(Vault::Signs);
        let issuer = opened(step, &vault).await.unwrap();
        let publishes: BTreeSet<String> = publishes.into_iter().cloned().collect();
        assert_eq!(issuer.kid(), signs, "{step:?}");
        assert_eq!(published(&issuer), publishes, "{step:?}");
        let token = issuer.issue(&mut claims()).await.unwrap();
        assert!(verifies(&token, &issuer.jwks()), "{step:?}");
        let document = issuer.published_jwks(NOW).await.unwrap();
        let statement = document[KEY_STATEMENT_MEMBER].as_str().unwrap();
        let header = jsonwebtoken::decode_header(statement).unwrap();
        assert_eq!(header.kid.as_ref(), Some(states), "{step:?}");
    }
}

/// While some orchestrators announce and others sign, a token of either
/// verifies with the keys the other publishes.
#[tokio::test]
async fn orchestrators_one_step_apart_take_each_others_tokens() {
    let vault = StandIn::that(Vault::Signs);
    let announcing = opened(Some(SealVaultKey::Announced), &vault).await.unwrap();
    let signing = opened(Some(SealVaultKey::Signing), &vault).await.unwrap();
    let of_the_first = announcing.issue(&mut claims()).await.unwrap();
    let of_the_second = signing.issue(&mut claims()).await.unwrap();
    assert!(verifies(&of_the_first, &signing.jwks()));
    assert!(verifies(&of_the_second, &announcing.jwks()));
}

/// The vault stops answering: nothing is signed, with the environment's key
/// at hand or not, and the public keys are still published.
#[tokio::test]
async fn nothing_is_signed_when_the_vault_refuses() {
    for step in [SealVaultKey::Signing, SealVaultKey::Only] {
        let vault = StandIn::that(Vault::Signs);
        let issuer = opened(Some(step), &vault).await.unwrap();
        let before = issuer.jwks();
        vault.becomes(Vault::Refuses);

        let refused = issuer.issue(&mut claims()).await.unwrap_err();
        assert!(
            refused.to_string().contains("permission denied"),
            "{step:?}: {refused}"
        );
        assert_eq!(vault.asked(), 2, "{step:?}");
        let service = json!({ "sub": "svc" });
        let typed = issuer.sign_typed("seal-service+jwt", &service).await;
        assert!(typed.is_err(), "{step:?}");
        assert_eq!(issuer.jwks(), before, "{step:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_vault_that_never_answers_is_given_up_after_the_limit() {
    let vault = StandIn::that(Vault::Signs);
    let issuer = opened(Some(SealVaultKey::Only), &vault).await.unwrap();
    vault.becomes(Vault::NeverAnswers);
    let asked_at = tokio::time::Instant::now();

    let refused = issuer.issue(&mut claims()).await.unwrap_err();

    assert!(refused.to_string().contains("no answer"), "{refused}");
    assert!(asked_at.elapsed() < VAULT_ANSWER_LIMIT + Duration::from_secs(1));
}

#[tokio::test]
async fn a_request_refused_once_is_made_again() {
    let vault = StandIn::that(Vault::Signs);
    let issuer = opened(Some(SealVaultKey::Only), &vault).await.unwrap();
    vault.becomes(Vault::RefusesOnce);
    let token = issuer.issue(&mut claims()).await.unwrap();
    assert!(verifies(&token, &issuer.jwks()));
    assert_eq!(vault.asked(), 2);
}

/// A signature of another scheme or another version of the key would be
/// refused by every receiver, so it is no signature here either.
#[tokio::test]
async fn a_signature_the_published_key_does_not_verify_is_refused() {
    for wrong in [Vault::SignsWithPss, Vault::AnswersAsVersion(2)] {
        let vault = StandIn::that(Vault::Signs);
        let issuer = opened(Some(SealVaultKey::Only), &vault).await.unwrap();
        vault.becomes(wrong);
        assert!(issuer.issue(&mut claims()).await.is_err());

        // A key that signs so is found at the start.
        let vault = StandIn::that(wrong);
        assert!(opened(Some(SealVaultKey::Announced), &vault).await.is_err());
    }
}

/// The key statement is answered while the vault is away, until it ends, and
/// a failed renewal is not tried again for every reader.
#[tokio::test]
async fn the_last_key_statement_stands_until_it_ends() {
    let vault = StandIn::that(Vault::Signs);
    let issuer = opened(Some(SealVaultKey::Only), &vault).await.unwrap();
    let signed = issuer.published_jwks(NOW).await.unwrap();
    vault.becomes(Vault::Refuses);

    let later = NOW + KEY_STATEMENT_RENEWAL_SECONDS;
    assert_eq!(issuer.published_jwks(later).await.unwrap(), signed);
    let asked = vault.asked();
    assert_eq!(issuer.published_jwks(later + 1).await.unwrap(), signed);
    assert_eq!(vault.asked(), asked);

    let end = NOW + KEY_STATEMENT_LIFETIME_SECONDS;
    assert_eq!(issuer.published_jwks(end - 1).await.unwrap(), signed);
    assert!(issuer.published_jwks(end).await.is_err());

    // Without a statement that stands, a failure is remembered as well.
    let ended = end + KEY_STATEMENT_RENEWAL_SECONDS;
    assert!(issuer.published_jwks(ended).await.is_err());
    let asked = vault.asked();
    assert!(issuer.published_jwks(ended + 1).await.is_err());
    assert_eq!(vault.asked(), asked);

    vault.becomes(Vault::Signs);
    let again = ended + KEY_STATEMENT_RENEWAL_SECONDS;
    assert_ne!(issuer.published_jwks(again).await.unwrap(), signed);
}

/// However many read the keys, OpenBao is asked for one key statement at a
/// time: a reader with a statement that stands waits for nothing, and those
/// without one wait for the same answer.
#[tokio::test(start_paused = true)]
async fn readers_do_not_each_wait_for_a_vault_that_never_answers() {
    let vault = StandIn::that(Vault::Signs);
    let issuer = opened(Some(SealVaultKey::Only), &vault).await.unwrap();
    let signed = issuer.published_jwks(NOW).await.unwrap();

    vault.becomes(Vault::NeverAnswers);
    let due = NOW + KEY_STATEMENT_RENEWAL_SECONDS;
    let second = async {
        let asked_at = tokio::time::Instant::now();
        let document = issuer.published_jwks(due).await.unwrap();
        (document, asked_at.elapsed())
    };
    let (first, (second, waited)) = tokio::join!(issuer.published_jwks(due), second);
    assert_eq!((first.unwrap(), second), (signed.clone(), signed));
    assert_eq!(waited, Duration::ZERO);

    let ended = NOW + KEY_STATEMENT_LIFETIME_SECONDS;
    vault.becomes(Vault::NeverAnswers);
    let asked_at = tokio::time::Instant::now();
    let (first, second) = tokio::join!(issuer.published_jwks(ended), issuer.published_jwks(ended));
    assert!(first.is_err() && second.is_err());
    assert_eq!(vault.asked(), 1);
    assert!(asked_at.elapsed() < VAULT_ANSWER_LIMIT + Duration::from_secs(1));
}

#[tokio::test]
async fn no_issuer_opens_without_the_vault_its_setting_names() {
    for step in [
        SealVaultKey::Announced,
        SealVaultKey::Signing,
        SealVaultKey::Only,
    ] {
        // No OpenBao is configured.
        let none = open_issuer(&seal(Some(step)), ISSUER, &environment(Some(step)), None).await;
        assert!(refusal(none).contains("spec.secrets.backend"), "{step:?}");
        // It is, and does not sign.
        let vault = StandIn::that(Vault::Refuses);
        let refused = refusal(opened(Some(step), &vault).await);
        assert!(refused.contains(SEAL_TRANSIT_KEY), "{step:?}: {refused}");
    }
}

/// `only` drops the environment's key for good, so it is not reached by the
/// setting alone.
#[tokio::test]
async fn only_is_refused_while_the_environments_key_is_set() {
    let vault: Arc<dyn SealTransit> = StandIn::that(Vault::Signs);
    let only = seal(Some(SealVaultKey::Only));
    let refused = refusal(open_issuer(&only, ISSUER, &environment(None), Some(vault)).await);
    for named in ["AEGIS_SEAL_PRIVATE_KEY", "announced", "signing", "enrolled"] {
        assert!(refused.contains(named), "{refused}");
    }
}

#[tokio::test]
async fn announced_and_signing_need_the_environments_key() {
    for step in [SealVaultKey::Announced, SealVaultKey::Signing] {
        let vault: Arc<dyn SealTransit> = StandIn::that(Vault::Signs);
        let none = EnvironmentKeys::default();
        let refused = refusal(open_issuer(&seal(Some(step)), ISSUER, &none, Some(vault)).await);
        assert!(refused.contains("AEGIS_SEAL_PRIVATE_KEY"), "{refused}");
    }
}

#[tokio::test]
async fn the_move_is_refused_during_another_change_of_key() {
    let held = |next: bool| EnvironmentKeys {
        current: Some(environment_pem()),
        next: next.then(|| VAULT_PEM.to_string()),
        previous: (!next).then(|| VAULT_PEM.to_string()),
    };
    for next in [true, false] {
        let vault: Arc<dyn SealTransit> = StandIn::that(Vault::Signs);
        let announced = seal(Some(SealVaultKey::Announced));
        let refused = refusal(open_issuer(&announced, ISSUER, &held(next), Some(vault)).await);
        assert!(refused.contains("AEGIS_SEAL_NEXT_PRIVATE_KEY"), "{refused}");
        // Without the setting that change goes on as it did.
        let plain = open_issuer(&seal(None), ISSUER, &held(next), None).await;
        assert_eq!(published(&plain.unwrap()).len(), 2);
    }
}

#[tokio::test]
async fn a_key_that_is_not_rsa_is_refused() {
    let vault: Arc<dyn SealTransit> = Arc::new(StandIn {
        // A P-256 public key.
        public_pem: "-----BEGIN PUBLIC KEY-----\n\
MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEaxfR8uEsQkf4vOblY6RA8ncDfYEt\n\
6zOg9KE5RdiYwpZP40Li/hp/m47n60p8D54WK84zV2sxXs7LtkBoN79R9Q==\n\
-----END PUBLIC KEY-----\n",
        now: Mutex::new(Vault::Signs),
        asked: AtomicUsize::new(0),
    });
    let none = EnvironmentKeys::default();
    let only = seal(Some(SealVaultKey::Only));
    let refused = refusal(open_issuer(&only, ISSUER, &none, Some(vault)).await);
    assert!(refused.contains("not an RSA key"), "{refused}");
}
