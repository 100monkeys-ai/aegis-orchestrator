// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Where the SEAL signing key is kept (AEGIS ADR-034; zaru ITEM-1553)
//!
//! The key that signs every SEAL token is `AEGIS_SEAL_PRIVATE_KEY` from the
//! environment, or the OpenBao Transit key [`SEAL_TRANSIT_KEY`], which never
//! leaves OpenBao: the orchestrator sends what is to be signed and reads the
//! public half. `spec.seal.vault_key` says which, and [`open_issuer`] makes
//! the issuer it asks for.
//!
//! ## Moving the key into OpenBao
//!
//! 1. Every orchestrator runs a version that knows the setting.
//! 2. `announced` on every one: the environment's key signs, both are
//!    published, and edges take the second one from the key statement
//!    ([`super::key_statement`]).
//! 3. `signing`, once every receiver holds both keys: OpenBao's key signs,
//!    and the environment's key signs the key statement.
//! 4. `only`, once no token of the environment's key can still be valid and
//!    every edge holds OpenBao's key: `AEGIS_SEAL_PRIVATE_KEY` is taken away
//!    in the same change.
//!
//! Steps 2 and 3 are undone by the step before. Step 4 is not: an edge that
//! has dropped the old key takes nothing it signs.
//!
//! ## When OpenBao does not answer
//!
//! Nothing is signed. No other key is used in its place, whatever the
//! environment holds. The public keys stay published.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use async_trait::async_trait;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use jsonwebtoken::jwk::{Jwk, ThumbprintHash};
use jsonwebtoken::{Algorithm, DecodingKey};

use super::signature::SecurityTokenIssuer;
use crate::domain::node_config::{SealConfig, SealVaultKey};

/// The Transit key that signs SEAL tokens.
pub const SEAL_TRANSIT_KEY: &str = "seal-root-key";

/// The version of it that signs. A version made later in OpenBao is not
/// used: no receiver was told of it.
pub const SEAL_TRANSIT_KEY_VERSION: u64 = 1;

/// How long one signature may take, a second try included.
pub const VAULT_ANSWER_LIMIT: Duration = Duration::from_secs(5);

/// What the check at the start signs. It is no JWS: it has no `.`.
const START_CHECK: &str = "AEGIS SEAL signing key check";

/// The smallest RSA modulus taken, in bits.
const SMALLEST_MODULUS_BITS: usize = 2048;

/// What [`VaultSealKey`] needs of OpenBao: the Transit client the
/// orchestrator already holds (`OpenBaoSecretStore`).
#[async_trait]
pub trait SealTransit: Send + Sync {
    /// The public half of `version` of `key`, as a PEM SubjectPublicKeyInfo.
    async fn rsa_public_key(&self, key: &str, version: u64) -> Result<String, String>;
    /// The RSA PKCS#1 v1.5 signature with SHA-256 of `data` under `version`
    /// of `key`, as Transit writes it: `vault:v<version>:<base64>`.
    async fn rs256_sign(&self, key: &str, version: u64, data: &[u8]) -> Result<String, String>;
}

/// The SEAL signing key in OpenBao.
pub struct VaultSealKey {
    transit: Arc<dyn SealTransit>,
    /// The RFC 7638 thumbprint of the public key.
    kid: String,
    /// The public key as a JWK, published under [`Self::kid`].
    jwk: serde_json::Value,
    /// The published key: every signature is checked with it.
    published: DecodingKey,
}

impl VaultSealKey {
    /// Read the key's public half and have it sign once.
    ///
    /// # Errors
    ///
    /// Returns an error when OpenBao does not answer, when the key is no RSA
    /// key of at least 2048 bits, or when its signature does not verify.
    pub async fn connect(transit: Arc<dyn SealTransit>) -> Result<Self> {
        let read = transit.rsa_public_key(SEAL_TRANSIT_KEY, SEAL_TRANSIT_KEY_VERSION);
        let pem = tokio::time::timeout(VAULT_ANSWER_LIMIT, read)
            .await
            .map_err(|_| anyhow!("no answer within {} s", VAULT_ANSWER_LIMIT.as_secs()))
            .and_then(|answer| answer.map_err(|e| anyhow!(e)))
            .with_context(|| format!("OpenBao's key {SEAL_TRANSIT_KEY} could not be read"))?;
        let mut jwk = jwk_of(&pem)
            .with_context(|| format!("OpenBao's key {SEAL_TRANSIT_KEY} cannot sign SEAL tokens"))?;
        let kid = jwk.thumbprint(ThumbprintHash::SHA256);
        jwk.common.key_id = Some(kid.clone());
        let key = Self {
            transit,
            published: DecodingKey::from_jwk(&jwk)?,
            jwk: serde_json::to_value(&jwk)?,
            kid,
        };
        let started = Instant::now();
        key.sign(START_CHECK).await?;
        tracing::info!(
            kid = key.kid,
            milliseconds = started.elapsed().as_millis() as u64,
            "OpenBao signs with the SEAL key"
        );
        Ok(key)
    }

    pub fn kid(&self) -> &str {
        &self.kid
    }

    pub fn jwk(&self) -> &serde_json::Value {
        &self.jwk
    }

    /// The RS256 signature of `input`, base64url without padding as a JWS
    /// carries it. A first refusal is tried once more, within
    /// [`VAULT_ANSWER_LIMIT`] for both.
    ///
    /// # Errors
    ///
    /// Returns an error when OpenBao does not sign in that time, and when
    /// what it answers is not this key's RS256 signature.
    pub async fn sign(&self, input: &str) -> Result<String> {
        let started = Instant::now();
        let answer = tokio::time::timeout(VAULT_ANSWER_LIMIT, async {
            match self.ask(input).await {
                Ok(signature) => Ok(signature),
                Err(error) => {
                    tracing::warn!(error, "OpenBao made no SEAL signature; asking once more");
                    self.ask(input).await
                }
            }
        })
        .await;
        let signature = match answer {
            Ok(Ok(signature)) => self.checked(input, &signature),
            Ok(Err(error)) => Err(anyhow!(error)),
            Err(_) => Err(anyhow!(
                "no answer within {} s",
                VAULT_ANSWER_LIMIT.as_secs()
            )),
        };
        metrics::histogram!("aegis_seal_vault_signature_seconds")
            .record(started.elapsed().as_secs_f64());
        signature.map_err(|error| {
            metrics::counter!("aegis_seal_vault_signature_failures_total").increment(1);
            tracing::error!(%error, "OpenBao made no SEAL signature; nothing was signed");
            anyhow!("OpenBao made no signature with {SEAL_TRANSIT_KEY}: {error}")
        })
    }

    async fn ask(&self, input: &str) -> Result<String, String> {
        self.transit
            .rs256_sign(SEAL_TRANSIT_KEY, SEAL_TRANSIT_KEY_VERSION, input.as_bytes())
            .await
    }

    /// `answer` as a JWS signature, when it is this key's over `input`.
    fn checked(&self, input: &str, answer: &str) -> Result<String> {
        let prefix = format!("vault:v{SEAL_TRANSIT_KEY_VERSION}:");
        let encoded = answer
            .strip_prefix(&prefix)
            .ok_or_else(|| anyhow!("its answer does not begin with {prefix}"))?;
        let signature = URL_SAFE_NO_PAD.encode(STANDARD.decode(encoded)?);
        let holds = jsonwebtoken::crypto::verify(
            &signature,
            input.as_bytes(),
            &self.published,
            Algorithm::RS256,
        )?;
        if !holds {
            bail!("its answer is not an RS256 signature of the published key");
        }
        Ok(signature)
    }
}

/// The JWK of a PEM RSA SubjectPublicKeyInfo, without a `kid`.
fn jwk_of(pem: &str) -> Result<Jwk> {
    use x509_parser::prelude::FromDer as _;
    use x509_parser::public_key::PublicKey;
    let (_, block) = x509_parser::pem::parse_x509_pem(pem.as_bytes())
        .map_err(|e| anyhow!("its public key is not PEM: {e}"))?;
    let (_, info) = x509_parser::x509::SubjectPublicKeyInfo::from_der(&block.contents)
        .map_err(|e| anyhow!("its public key does not parse: {e}"))?;
    let PublicKey::RSA(key) = info
        .parsed()
        .map_err(|e| anyhow!("its public key does not parse: {e}"))?
    else {
        bail!("it is not an RSA key");
    };
    // DER writes a leading zero byte where the first bit is set; a JWK none.
    let unsigned = |number: &[u8]| -> Vec<u8> {
        number.iter().copied().skip_while(|b| *b == 0).collect()
    };
    let modulus = unsigned(key.modulus);
    if modulus.len() * 8 < SMALLEST_MODULUS_BITS {
        bail!("it is shorter than {SMALLEST_MODULUS_BITS} bits");
    }
    Ok(serde_json::from_value(serde_json::json!({
        "kty": "RSA",
        "use": "sig",
        "alg": "RS256",
        "n": URL_SAFE_NO_PAD.encode(modulus),
        "e": URL_SAFE_NO_PAD.encode(unsigned(key.exponent)),
    }))?)
}

/// The SEAL keys the environment holds, each a PEM RSA private key.
#[derive(Default)]
pub struct EnvironmentKeys {
    /// `AEGIS_SEAL_PRIVATE_KEY`.
    pub current: Option<String>,
    /// `AEGIS_SEAL_NEXT_PRIVATE_KEY`.
    pub next: Option<String>,
    /// `AEGIS_SEAL_PREVIOUS_PRIVATE_KEY`.
    pub previous: Option<String>,
}

/// The issuer `seal` asks for, named `issuer`, of the keys `environment`
/// holds and the one `vault` does; `vault` is `None` where no OpenBao is
/// configured, which the in-memory secret store is not.
///
/// # Errors
///
/// Returns an error, and the orchestrator does not start, when a key the
/// setting needs is absent or cannot sign, and when one is set that the
/// setting does not use.
pub async fn open_issuer(
    seal: &SealConfig,
    issuer: &str,
    environment: &EnvironmentKeys,
    vault: Option<Arc<dyn SealTransit>>,
) -> Result<SecurityTokenIssuer> {
    let of_the_environment = || {
        let pem = environment.current.as_deref().ok_or_else(|| {
            anyhow!(
                "SEAL private key not configured: set AEGIS_SEAL_PRIVATE_KEY \
                 (PEM-encoded RSA private key)"
            )
        })?;
        SecurityTokenIssuer::new(pem, issuer, seal)
            .context("Failed to initialize SEAL token issuer from AEGIS_SEAL_PRIVATE_KEY")
    };
    let Some(step) = seal.vault_key else {
        // zaru ITEM-2138: one of these is set only while the key is being
        // changed.
        return of_the_environment()?
            .with_key_beside(environment.next.as_deref(), environment.previous.as_deref())
            .context(
                "Failed to read AEGIS_SEAL_NEXT_PRIVATE_KEY or AEGIS_SEAL_PREVIOUS_PRIVATE_KEY",
            );
    };
    if environment.next.is_some() || environment.previous.is_some() {
        bail!(
            "spec.seal.vault_key is set, and so is AEGIS_SEAL_NEXT_PRIVATE_KEY or \
             AEGIS_SEAL_PREVIOUS_PRIVATE_KEY: finish or undo that change of key first"
        );
    }
    if step == SealVaultKey::Only && environment.current.is_some() {
        bail!(
            "spec.seal.vault_key is only, but AEGIS_SEAL_PRIVATE_KEY is still set. `only` \
             stops publishing that key: every token it signed is refused from then on, and \
             an edge that holds no other key takes no command until it is enrolled again. \
             It cannot be undone. Run every orchestrator on `announced`, then on `signing` \
             until its last token has ended and every edge holds OpenBao's key; then take \
             AEGIS_SEAL_PRIVATE_KEY away and set `only`"
        );
    }
    let vault = vault.ok_or_else(|| {
        anyhow!("spec.seal.vault_key is set, but spec.secrets.backend configures no OpenBao")
    })?;
    let key = VaultSealKey::connect(vault).await?;
    match step {
        SealVaultKey::Announced => of_the_environment()?.announcing(key),
        SealVaultKey::Signing => of_the_environment()?.switched_to(key),
        SealVaultKey::Only => SecurityTokenIssuer::in_vault(key, issuer, seal),
    }
}

#[cfg(test)]
#[path = "signing_key_tests.rs"]
pub(crate) mod tests;
