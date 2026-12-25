// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # SEAL JWT Signing Utilities (BC-12, ADR-035 §3.3)
//!
//! Provides RSA-256 JWT issuance and verification for SEAL SecurityTokens.
//! Two structs mirror the split between who creates tokens (orchestrator)
//! and who verifies them (also orchestrator, but potentially from multiple
//! code paths):
//!
//! - [`SecurityTokenIssuer`] — signs new JWTs with the orchestrator's private RSA key.
//! - [`SecurityTokenVerifier`] — validates incoming JWTs against the public key.
//!
//! ## Key Management (Phase 1)
//!
//! ⚠️ Phase 1 — RSA PEM keys are loaded from disk at startup. Phase 3 will
//! replace this with OpenBao Transit Engine key management so the private key
//! never touches the orchestrator process memory (see ADR-034 §Transit Engine).
//!
//! ## Token Lifetime
//!
//! Tokens are issued with a 1-hour `exp` claim. Agents must re-attest after
//! expiry; the session is automatically revoked when the matching `Execution`
//! completes, whichever comes first.
//!
//! See ADR-035 §3.3, AGENTS.md §SecurityToken.

use crate::domain::node_config::SealConfig;
use crate::infrastructure::seal::envelope::{AudienceClaim, ContextClaims};
use crate::infrastructure::seal::key_statement::{
    KeyStatementClaims, KEY_STATEMENT_LIFETIME_SECONDS, KEY_STATEMENT_MEMBER,
    KEY_STATEMENT_RENEWAL_SECONDS, KEY_STATEMENT_TYP,
};
use anyhow::Result;
use jsonwebtoken::{
    decode, encode, Algorithm, DecodingKey, EncodingKey, Header, TokenData, Validation,
};

/// Validates RSA-256 signed SEAL SecurityTokens (JWTs).
///
/// ⚠️ Phase 1 — Uses a static RSA public key loaded from PEM. Phase 3 will
/// use OpenBao's Transit Engine so the key is never held in process memory.
pub struct SecurityTokenVerifier {
    decoding_key: DecodingKey,
    expected_issuer: String,
    expected_audiences: Vec<String>,
}

impl SecurityTokenVerifier {
    pub fn new(pem: &str, expected_issuer: &str, expected_audiences: &[&str]) -> Result<Self> {
        if expected_issuer.is_empty() {
            return Err(anyhow::anyhow!("expected_issuer must not be empty"));
        }
        if expected_audiences.is_empty() {
            return Err(anyhow::anyhow!("expected_audiences must not be empty"));
        }
        let decoding_key = DecodingKey::from_rsa_pem(pem.as_bytes())?;
        Ok(Self {
            decoding_key,
            expected_issuer: expected_issuer.to_string(),
            expected_audiences: expected_audiences.iter().map(|s| s.to_string()).collect(),
        })
    }

    /// Validate `token_str` and return the decoded [`ContextClaims`].
    ///
    /// Checks `exp`, `iss`, and `aud` claims as required spec claims.
    ///
    /// # Errors
    ///
    /// Returns an error if the token signature is invalid, the token has
    /// expired, or the issuer/audience do not match the configured values.
    pub fn verify(&self, token_str: &str) -> Result<TokenData<ContextClaims>> {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        validation.set_issuer(&[&self.expected_issuer]);
        validation.set_audience(
            &self
                .expected_audiences
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );

        let token_data = decode::<ContextClaims>(token_str, &self.decoding_key, &validation)?;
        Ok(token_data)
    }
}

/// An RSA signing key and how it is published.
struct SealKey {
    encoding_key: EncodingKey,
    /// The RFC 7638 thumbprint of the public key, the same on every node
    /// holding the key.
    kid: String,
    /// The public key as a JWK, published under [`Self::kid`].
    jwk: serde_json::Value,
}

impl SealKey {
    fn from_pem(pem: &str) -> Result<Self> {
        let encoding_key = EncodingKey::from_rsa_pem(pem.as_bytes())?;
        let mut jwk = jsonwebtoken::jwk::Jwk::from_encoding_key(&encoding_key, Algorithm::RS256)?;
        let kid = jwk.thumbprint(jsonwebtoken::jwk::ThumbprintHash::SHA256);
        jwk.common.key_id = Some(kid.clone());
        jwk.common.public_key_use = Some(jsonwebtoken::jwk::PublicKeyUse::Signature);
        Ok(Self {
            encoding_key,
            kid,
            jwk: serde_json::to_value(&jwk)?,
        })
    }

    /// `claims` as an RS256 JWS naming this key, of header `typ` `typ`, or
    /// `JWT` when it is `None`.
    fn sign<T: serde::Serialize>(&self, typ: Option<&str>, claims: &T) -> Result<String> {
        let mut header = Header::new(Algorithm::RS256);
        if let Some(typ) = typ {
            header.typ = Some(typ.to_string());
        }
        header.kid = Some(self.kid.clone());
        Ok(encode(&header, claims, &self.encoding_key)?)
    }
}

/// The second key of an issuer whose key is being changed (zaru ITEM-2138).
enum KeyBeside {
    /// The key this issuer signs with next.
    Next(SealKey),
    /// The key this issuer signed with before. It still signs the key
    /// statement, for an edge that holds no other.
    Previous(SealKey),
}

impl KeyBeside {
    fn key(&self) -> &SealKey {
        match self {
            Self::Next(key) | Self::Previous(key) => key,
        }
    }
}

/// Issues RSA-256 signed SEAL SecurityTokens (JWTs).
///
/// ⚠️ Phase 1 — Uses a static RSA private key loaded from PEM. Phase 3 will
/// use OpenBao's Transit Engine so the private key is never held in process memory.
pub struct SecurityTokenIssuer {
    /// The key every token is signed with and names by its `kid`.
    key: SealKey,
    /// A second key, while the key is being changed.
    beside: Option<KeyBeside>,
    /// The key statement last signed, and when.
    statement: std::sync::Mutex<Option<(i64, String)>>,
    issuer: String,
    /// The `aud` every token names: `spec.seal.audiences`.
    audiences: Vec<String>,
    /// How long a token lives: `spec.seal.token_ttl_seconds`.
    token_ttl_seconds: i64,
}

impl SecurityTokenIssuer {
    pub fn new(pem: &str, issuer: &str, seal: &SealConfig) -> Result<Self> {
        if issuer.is_empty() {
            return Err(anyhow::anyhow!("issuer must not be empty"));
        }
        Ok(Self {
            key: SealKey::from_pem(pem)?,
            beside: None,
            statement: std::sync::Mutex::new(None),
            issuer: issuer.to_string(),
            audiences: seal.audiences.clone(),
            token_ttl_seconds: i64::try_from(seal.token_ttl_seconds)?,
        })
    }

    /// This issuer while its key is being changed (zaru ITEM-2138; the steps
    /// are in [`super::key_statement`]): `next` is the key it signs with
    /// after the switch, `previous` the one it signed with before. With
    /// neither it stays as it is.
    ///
    /// # Errors
    ///
    /// Returns an error when both are given, when one is no RSA private key,
    /// or when it is the key this issuer signs with already.
    pub fn with_key_beside(mut self, next: Option<&str>, previous: Option<&str>) -> Result<Self> {
        let beside = match (next, previous) {
            (None, None) => return Ok(self),
            (Some(_), Some(_)) => {
                anyhow::bail!("a next and a previous SEAL key are set; a change has one of them")
            }
            (Some(pem), None) => KeyBeside::Next(SealKey::from_pem(pem)?),
            (None, Some(pem)) => KeyBeside::Previous(SealKey::from_pem(pem)?),
        };
        if beside.key().kid == self.key.kid {
            anyhow::bail!("the next or previous SEAL key is the current one");
        }
        self.beside = Some(beside);
        Ok(self)
    }

    /// The `kid` every token this issuer signs names.
    pub fn kid(&self) -> &str {
        &self.key.kid
    }

    /// The JWKS publishing this issuer's public key, and the one beside it
    /// while the key is being changed.
    pub fn jwks(&self) -> serde_json::Value {
        let keys: Vec<_> = std::iter::once(&self.key)
            .chain(self.beside.as_ref().map(KeyBeside::key))
            .map(|key| &key.jwk)
            .collect();
        serde_json::json!({ "keys": keys })
    }

    /// [`Self::jwks`] with the key statement an edge reads, as
    /// `GET /v1/seal/jwks` answers it at `now` (seconds since the Unix epoch).
    ///
    /// # Errors
    ///
    /// Returns an error if the statement cannot be signed.
    pub fn published_jwks(&self, now: i64) -> Result<serde_json::Value> {
        let mut document = self.jwks();
        document[KEY_STATEMENT_MEMBER] = self.key_statement(now)?.into();
        Ok(document)
    }

    /// The statement naming every key of [`Self::jwks`], signed by the key an
    /// edge already holds: the previous one while there is one. It is signed
    /// again once it is [`KEY_STATEMENT_RENEWAL_SECONDS`] old.
    fn key_statement(&self, now: i64) -> Result<String> {
        let mut last = self.statement.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((signed_at, statement)) = last.as_ref() {
            if (*signed_at..signed_at + KEY_STATEMENT_RENEWAL_SECONDS).contains(&now) {
                return Ok(statement.clone());
            }
        }
        let signer = match &self.beside {
            Some(KeyBeside::Previous(key)) => key,
            Some(KeyBeside::Next(_)) | None => &self.key,
        };
        let claims = KeyStatementClaims {
            iss: self.issuer.clone(),
            keys: std::iter::once(&self.key)
                .chain(self.beside.as_ref().map(KeyBeside::key))
                .map(|key| key.jwk.clone())
                .collect(),
            iat: now,
            exp: now + KEY_STATEMENT_LIFETIME_SECONDS,
        };
        let statement = signer.sign(Some(KEY_STATEMENT_TYP), &claims)?;
        *last = Some((now, statement.clone()));
        Ok(statement)
    }

    /// Sign and encode `claims` as an RS256 JWT string.
    ///
    /// Sets `claims.iss` to the issuer, `claims.aud` to the configured
    /// audiences, and `claims.iat` to now. `claims.exp` is now plus the
    /// configured lifetime, or sooner when the caller already set an earlier
    /// `exp` (a workload session ends no later than its machine token). The
    /// caller reads them back.
    /// The returned string is the raw JWT (three base64url-encoded segments
    /// separated by `.`) suitable for embedding in an [`crate::infrastructure::seal::envelope::SealEnvelope`].
    ///
    /// # Errors
    ///
    /// Returns an error if the `EncodingKey` is invalid or serialization fails.
    pub fn issue(&self, claims: &mut ContextClaims) -> Result<String> {
        let now = chrono::Utc::now().timestamp();
        claims.iss = Some(self.issuer.clone());
        claims.aud = Some(match self.audiences.as_slice() {
            [audience] => AudienceClaim::Single(audience.clone()),
            audiences => AudienceClaim::Multiple(audiences.to_vec()),
        });
        claims.iat = Some(now);
        let lifetime = now + self.token_ttl_seconds;
        claims.exp = Some(match claims.exp {
            Some(earlier) if earlier < lifetime => earlier,
            _ => lifetime,
        });
        self.key.sign(None, claims)
    }

    /// The issuer every token this key signs names: the deployment's origin.
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Sign `claims` as an RS256 JWS of header `typ` `typ` with this key and
    /// its `kid`, the claims exactly as given: for a JWS that is not a SEAL
    /// security token, such as a mint attestation (Carbon Forge ADR-0222 D3).
    ///
    /// # Errors
    ///
    /// Returns an error if serialization or signing fails.
    pub fn sign_typed<T: serde::Serialize>(&self, typ: &str, claims: &T) -> Result<String> {
        self.key.sign(Some(typ), claims)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The JWKS roll, step 2: every SEAL security token names its key by
    /// `kid`, the RFC 7638 thumbprint of the public key, and the JWKS the
    /// gateway and Carbon Forge read publishes that key under that `kid`.
    #[test]
    fn an_issued_token_names_its_key_by_kid_and_the_jwks_publishes_it() {
        use base64::Engine as _;
        use sha2::Digest as _;
        let issuer = SecurityTokenIssuer::new(
            TEST_RSA_PRIVATE_PEM,
            "https://api.example.test",
            &SealConfig::default(),
        )
        .expect("issuer");
        let mut claims = make_claims_single_aud(None, Some("aegis-agents"), 3600);
        let token = issuer.issue(&mut claims).expect("token");
        let header = jsonwebtoken::decode_header(&token).expect("header");

        let jwks = issuer.jwks();
        let keys = jwks["keys"].as_array().cloned().unwrap_or_default();
        assert_eq!(
            keys.len(),
            1,
            "the JWKS does not publish the one key: {jwks}"
        );
        let key = &keys[0];
        let (n, e) = (
            key["n"].as_str().unwrap_or(""),
            key["e"].as_str().unwrap_or(""),
        );
        // RFC 7638: SHA-256 over the required members, lexicographic, no spaces.
        let thumbprint = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            sha2::Sha256::digest(format!(r#"{{"e":"{e}","kty":"RSA","n":"{n}"}}"#).as_bytes()),
        );
        assert_eq!(key["kty"], "RSA");
        assert_eq!(key["alg"], "RS256");
        assert_eq!(key["use"], "sig");
        assert_eq!(
            key["kid"].as_str(),
            Some(thumbprint.as_str()),
            "the kid is not the key's thumbprint"
        );
        assert_eq!(issuer.kid(), thumbprint);
        assert_eq!(
            header.kid.as_deref(),
            Some(thumbprint.as_str()),
            "the token names no kid, or another"
        );

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&["https://api.example.test"]);
        validation.set_audience(&["aegis-agents"]);
        let published = DecodingKey::from_rsa_components(n, e).expect("the published key");
        decode::<ContextClaims>(&token, &published, &validation)
            .expect("the token does not verify with the key the JWKS publishes");
        assert!(DecodingKey::from_rsa_pem(TEST_RSA_PUBLIC_PEM.as_bytes()).is_ok());
    }

    /// `spec.seal` is live: every token names the configured audiences and
    /// lives the configured time from its issue, whatever the caller set.
    #[test]
    fn an_issued_token_names_the_configured_audiences_and_lives_the_configured_time() {
        let seal = SealConfig {
            audiences: vec!["aegis-agents".to_string(), "carbon-forge".to_string()],
            token_ttl_seconds: 120,
        };
        let issuer =
            SecurityTokenIssuer::new(TEST_RSA_PRIVATE_PEM, "https://api.example.test", &seal)
                .expect("issuer");
        let mut claims = make_claims_single_aud(None, Some("someone-else"), 3600);
        let token = issuer.issue(&mut claims).expect("token");

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&["https://api.example.test"]);
        validation.set_audience(&["carbon-forge"]);
        let decoded = decode::<ContextClaims>(
            &token,
            &DecodingKey::from_rsa_pem(TEST_RSA_PUBLIC_PEM.as_bytes()).expect("key"),
            &validation,
        )
        .expect("the token names the configured audiences");
        match decoded.claims.aud {
            Some(AudienceClaim::Multiple(ref audiences)) => {
                assert_eq!(audiences, &seal.audiences)
            }
            ref other => panic!("the token names {other:?}, not the configured audiences"),
        }
        let (iat, exp) = (
            decoded.claims.iat.expect("iat"),
            decoded.claims.exp.expect("exp"),
        );
        assert_eq!(
            exp - iat,
            120,
            "the token does not live the configured time"
        );
        assert_eq!(
            (claims.aud.is_some(), claims.exp, claims.iat),
            (true, Some(exp), Some(iat)),
            "the caller is not handed the claims the token carries"
        );
    }

    // Minimal 2048-bit RSA key pair for testing only – never use in production.
    const TEST_RSA_PRIVATE_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAmWtpvUNARl+B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfx\nHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQn\nrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF+Twd1O4H2OMhYk6iATQqGzJQxKnd\nHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfdoNTqhedK2ImTQ0JDFwt5e1c/XCLT\nj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ//4kPyI0ik5AZAOZ0o2RSEZn0Gei\nW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQIDAQABAoIBAAEnNkNJUYPRDSzj\n6N6BEZeAp5WrVdIEhQLiR0dJXqhJ/4qD+CkWzpr2J0Lv6qmXIqYaLub+UzqqJBgp\nFdGIsFyK9T6egbTnilWcitSEXqM0zMdltix03/PQE4y+5bo/FkAvT3EEe5Kx4o8/\n64SDhqjwM3e/eRGRAJQVzOuiAIB5oy2JdDxa0JZXHU8ilKahu2GjpBAGajLD5T17\nZjHKsIfLJAQSqfxfCMnBIhqLVlUuWDoEIoBKv6bGHC7D6ElxvZRpb9JFuuigs/l5\n8rg+R7bv+7Uz9P0FVyyLFRt5puQJa1SuwgHhfK0KDnssWbeJhVXvmeSa3Z2cl0Wp\nbWT/XgECgYEA0iCyFhn3hnLlXBJHZGlTm/6qJpcSX9fIoLKMm1/GEXHJqSqyhWdE\nC7vJOkySHbNQ36sxxI+P2DteaEZMMwimzNFmw7Em1g334eTmXAhr/1qrFWzjysTN\nJWlsDfh7uDg/RO52P0kK723uvIrh82lf5Dva3wt99TH/R3TzLKXNbEsCgYEAuul/\nbE4glHKI9v4OZowrhBMnNCjpHMzS0aMLKpsu07ZVPn1HKnqxtt4IioiHQ9O0UcV6\nbXSYLhf42VxJYZ4xQ7uDGeB0Z84Pkd+d1S7ughV7QgweaIHmfAQAg+iSolOlcvyz\nM58zShVXiSaqzNp75Ai1tjkbuo/HWgLwvIDydrsCgYEAkwQXNYlzepkWykVrt+BN\nhD44lAls7KvQDkb+Q5NNxFTFkFt0TgwDOuZnEygRr0APnH5tsqXzMYnQMsrEc4xh\nD7qO2OowTuG1BlKdrdSioyWvv6zQ78Sj98H7vQaWoTyRX8wr5XlYck6LE1VkY2bd\nlZUfPKEQvqX9guRbY2iaAmMCgYA5Ptpv6V3BGXMpcpYmgjexs8wGBaGf2HuZCT6a\nRf0JioaBJQ1uzTUwtMAY7ce/1k8b3EeqzlLtixoEOGehJjogbIWynzQHtuy92KcW\na9FQthOSHvQRPffBc9hUjh6a6NN7bDnWTaP/xJmSv+z/4MqhBKnirYr4kKCVyODC\nWxvnkQKBgQDAL4bBoWRBtJJHLmMMgweY421W497kl4BvAiur36WT99fknp5ktqRU\nPxTp4+a+lU1gc393kfJvUeIVYX1vJs0tS+YkNVpCrC5hBmVaemd5Vav1q13+/sZ/\ncpc0iRy0EDCDXsAbf/guJdqShW1x1cB1moHFiM+8FsM80SsAZavjnQ==\n-----END RSA PRIVATE KEY-----";

    const TEST_RSA_PUBLIC_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAmWtpvUNARl+B9DenjbtD\nMcwfwkX4k7xYgkbLBJ7ON2VUPEfxHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nN\nzjKRElPSp5PDDigKYJePhxPl1bQnrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF\n+Twd1O4H2OMhYk6iATQqGzJQxKndHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfd\noNTqhedK2ImTQ0JDFwt5e1c/XCLTj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ\n//4kPyI0ik5AZAOZ0o2RSEZn0GeiW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96s\nyQIDAQAB\n-----END PUBLIC KEY-----";

    fn make_claims(iss: Option<&str>, aud: Option<Vec<String>>, exp_offset: i64) -> ContextClaims {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        ContextClaims {
            sub: "agent-1".to_string(),
            security_context: "test".to_string(),
            iss: iss.map(|s| s.to_string()),
            aud: aud.map(AudienceClaim::Multiple),
            exp: Some(now + exp_offset),
            iat: Some(now),
            nbf: None,
            jti: None,
            scp: "test".to_string(),
            wid: String::new(),
            exec_id: "exec-1".to_string(),
            tenant_id: None,
            task_summary: None,
        }
    }

    fn make_claims_single_aud(
        iss: Option<&str>,
        aud: Option<&str>,
        exp_offset: i64,
    ) -> ContextClaims {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        ContextClaims {
            sub: "agent-1".to_string(),
            security_context: "test".to_string(),
            iss: iss.map(|s| s.to_string()),
            aud: aud.map(|s| AudienceClaim::Single(s.to_string())),
            exp: Some(now + exp_offset),
            iat: Some(now),
            nbf: None,
            jti: None,
            scp: "test".to_string(),
            wid: String::new(),
            exec_id: "exec-1".to_string(),
            tenant_id: None,
            task_summary: None,
        }
    }

    fn sign_claims(claims: &ContextClaims) -> String {
        let encoding_key = EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_PEM.as_bytes()).unwrap();
        encode(&Header::new(Algorithm::RS256), claims, &encoding_key).unwrap()
    }

    #[test]
    fn test_verify_valid_token_with_iss_and_aud() {
        let claims = make_claims(
            Some("aegis-orchestrator"),
            Some(vec!["aegis-agents".to_string()]),
            3600,
        );
        let token = sign_claims(&claims);
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        assert!(verifier.verify(&token).is_ok());
    }

    #[test]
    fn test_verify_rejects_wrong_issuer() {
        let claims = make_claims(
            Some("untrusted-issuer"),
            Some(vec!["aegis-agents".to_string()]),
            3600,
        );
        let token = sign_claims(&claims);
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        assert!(verifier.verify(&token).is_err());
    }

    #[test]
    fn test_verify_rejects_wrong_audience() {
        let claims = make_claims(
            Some("aegis-orchestrator"),
            Some(vec!["wrong-audience".to_string()]),
            3600,
        );
        let token = sign_claims(&claims);
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        assert!(verifier.verify(&token).is_err());
    }

    #[test]
    fn test_verify_rejects_missing_iss() {
        let claims = make_claims(None, Some(vec!["aegis-agents".to_string()]), 3600);
        let token = sign_claims(&claims);
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        assert!(verifier.verify(&token).is_err());
    }

    #[test]
    fn test_verify_rejects_missing_aud() {
        let claims = make_claims(Some("aegis-orchestrator"), None, 3600);
        let token = sign_claims(&claims);
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        assert!(verifier.verify(&token).is_err());
    }

    #[test]
    fn test_verify_accepts_token_with_one_of_multiple_audiences() {
        let claims = make_claims(
            Some("aegis-orchestrator"),
            Some(vec!["aegis-agents".to_string()]),
            3600,
        );
        let token = sign_claims(&claims);
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["other-service", "aegis-agents"],
        )
        .unwrap();
        assert!(verifier.verify(&token).is_ok());
    }

    #[test]
    fn test_verify_rejects_expired_token() {
        let claims = make_claims(
            Some("aegis-orchestrator"),
            Some(vec!["aegis-agents".to_string()]),
            -3600,
        );
        let token = sign_claims(&claims);
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        assert!(verifier.verify(&token).is_err());
    }

    #[test]
    fn test_verify_accepts_string_aud() {
        // Token where aud is a single string (not an array) — both forms are valid per the JWT spec.
        let claims = make_claims_single_aud(Some("aegis-orchestrator"), Some("aegis-agents"), 3600);
        let token = sign_claims(&claims);
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        assert!(verifier.verify(&token).is_ok());
    }

    #[test]
    fn test_verify_rejects_wrong_string_aud() {
        let claims =
            make_claims_single_aud(Some("aegis-orchestrator"), Some("untrusted-audience"), 3600);
        let token = sign_claims(&claims);
        let verifier = SecurityTokenVerifier::new(
            TEST_RSA_PUBLIC_PEM,
            "aegis-orchestrator",
            &["aegis-agents"],
        )
        .unwrap();
        assert!(verifier.verify(&token).is_err());
    }

    #[test]
    fn test_new_rejects_empty_issuer() {
        assert!(SecurityTokenVerifier::new(TEST_RSA_PUBLIC_PEM, "", &["aegis-agents"]).is_err());
    }

    #[test]
    fn test_new_rejects_empty_audiences() {
        assert!(
            SecurityTokenVerifier::new(TEST_RSA_PUBLIC_PEM, "aegis-orchestrator", &[]).is_err()
        );
    }
}
