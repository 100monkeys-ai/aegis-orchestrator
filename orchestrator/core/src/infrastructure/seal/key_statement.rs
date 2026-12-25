// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The keys an edge holds next (zaru ITEM-2138)
//!
//! An edge pins the controller's keys and runs a command only under a seal
//! they verify. The controller changes its key with a *key statement*: a JWS
//! of header `typ` [`KEY_STATEMENT_TYP`], signed by a key the edge holds,
//! that names the issuer and every key the edge holds from then on. Whoever
//! carries a statement, a relay included, cannot make one.
//!
//! Core signs it ([`SecurityTokenIssuer::published_jwks`]) and publishes it
//! beside its keys, as the member [`KEY_STATEMENT_MEMBER`] of
//! `GET /v1/seal/jwks`. A change takes two steps:
//!
//! | Step | Core signs with | Beside it | The statement |
//! | --- | --- | --- | --- |
//! | before | old | | old, signed by old |
//! | announce | old | `AEGIS_SEAL_NEXT_PRIVATE_KEY`: new | old and new, signed by old |
//! | switch | new | `AEGIS_SEAL_PREVIOUS_PRIVATE_KEY`: old | old and new, signed by old |
//! | end | new | | new, signed by new |
//!
//! The document an edge keeps carries the issue time of the statement it took
//! last (`statement_iat`), and an edge takes only a newer one, so a statement
//! kept back cannot return a key that was dropped. A copy of the document
//! carries it too.
//!
//! **Clocks.** A statement is taken until
//! [`KEY_STATEMENT_EXPIRY_LEEWAY_SECONDS`] after it expires, the leeway a
//! command's seal has. Its issue time may lie ahead of the edge's clock by at
//! most [`KEY_STATEMENT_LIFETIME_SECONDS`]: an edge whose clock is slow still
//! takes it, and no statement can block later ones for longer than that.
//!
//! A statement is only as good as the key that signs it: after a key has
//! leaked, or is lost before the edges hold the next one, they are enrolled
//! again.
//!
//! [`SecurityTokenIssuer::published_jwks`]: super::signature::SecurityTokenIssuer::published_jwks

use jsonwebtoken::jwk::{AlgorithmParameters, Jwk, JwkSet, PublicKeyUse, ThumbprintHash};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The JWS `typ` of a key statement: no other token the SEAL issuer key signs
/// can be presented as one.
pub const KEY_STATEMENT_TYP: &str = "aegis-edge-keys+jwt";

/// The member of the published JWKS that carries the statement. A reader of a
/// JWKS ignores a member it does not know (RFC 7517, section 5).
pub const KEY_STATEMENT_MEMBER: &str = "aegis_key_statement";

/// How long a statement is valid after core signs it, in seconds.
pub const KEY_STATEMENT_LIFETIME_SECONDS: i64 = 3600;

/// How long after its expiry an edge still takes a statement, in seconds.
pub const KEY_STATEMENT_EXPIRY_LEEWAY_SECONDS: i64 = 60;

/// How long core answers one statement before it signs another, in seconds.
pub const KEY_STATEMENT_RENEWAL_SECONDS: i64 = 60;

/// The claims of a key statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyStatementClaims {
    /// The SEAL issuer, as its security tokens name it.
    pub iss: String,
    /// Every key the edge holds from now on, as JWKs.
    pub keys: Vec<Value>,
    pub iat: i64,
    pub exp: i64,
}

/// Why an edge does not take a statement. It keeps the keys it has.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyStatementError {
    #[error("this edge's pinned controller keys are unreadable: {0}")]
    BadPinnedKeys(String),
    #[error("it is not a key statement")]
    NotAStatement,
    #[error("no key this edge holds has signed the key statement")]
    UnknownSigner,
    #[error("the key statement does not verify: {0}")]
    Invalid(String),
    #[error("the key statement has expired")]
    Expired,
    #[error("the key statement was issued too far ahead of this edge's clock")]
    FromTheFuture,
    #[error("the key statement is no newer than the last one this edge took")]
    NotNewer,
    #[error("the key statement names no usable keys: {0}")]
    BadKeys(String),
}

/// The keys document an edge keeps: what it pinned when it enrolled, or what
/// the last statement it took names.
#[derive(Serialize, Deserialize)]
struct HeldKeys {
    iss: String,
    keys: Vec<Value>,
    /// The issue time of that statement; absent until there was one.
    #[serde(default)]
    statement_iat: i64,
}

/// The document an edge holding `pinned` keeps after `statement`, read at
/// `now` (seconds since the Unix epoch).
///
/// # Errors
///
/// Every refusal leaves the edge with the document it has.
pub fn take_key_statement(
    pinned: &str,
    statement: &str,
    now: i64,
) -> Result<String, KeyStatementError> {
    let bad_pinned = |e: serde_json::Error| KeyStatementError::BadPinnedKeys(e.to_string());
    let held: HeldKeys = serde_json::from_str(pinned).map_err(bad_pinned)?;
    let own: JwkSet = serde_json::from_str(pinned).map_err(bad_pinned)?;

    let header =
        jsonwebtoken::decode_header(statement).map_err(|_| KeyStatementError::NotAStatement)?;
    if header.typ.as_deref() != Some(KEY_STATEMENT_TYP) || header.alg != Algorithm::RS256 {
        return Err(KeyStatementError::NotAStatement);
    }
    let signer = header
        .kid
        .and_then(|kid| own.find(&kid))
        .ok_or(KeyStatementError::UnknownSigner)?;
    let key = DecodingKey::from_jwk(signer)
        .map_err(|e| KeyStatementError::BadPinnedKeys(e.to_string()))?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_required_spec_claims(&["iss"]);
    validation.set_issuer(&[held.iss.as_str()]);
    // Both times are read against `now`, below.
    validation.validate_exp = false;
    let claims = jsonwebtoken::decode::<KeyStatementClaims>(statement, &key, &validation)
        .map_err(|e| KeyStatementError::Invalid(e.to_string()))?
        .claims;

    if now
        > claims
            .exp
            .saturating_add(KEY_STATEMENT_EXPIRY_LEEWAY_SECONDS)
    {
        return Err(KeyStatementError::Expired);
    }
    if claims.iat > now.saturating_add(KEY_STATEMENT_LIFETIME_SECONDS) {
        return Err(KeyStatementError::FromTheFuture);
    }
    if claims.iat <= held.statement_iat {
        return Err(KeyStatementError::NotNewer);
    }
    check_keys(&claims.keys)?;

    serde_json::to_value(HeldKeys {
        iss: held.iss,
        keys: claims.keys,
        statement_iat: claims.iat,
    })
    .map(|document| document.to_string())
    .map_err(|e| KeyStatementError::BadKeys(e.to_string()))
}

/// Whether there is a key, and each is an RSA signing key whose `kid` is its
/// own thumbprint.
fn check_keys(keys: &[Value]) -> Result<(), KeyStatementError> {
    let bad = |why: &str| Err(KeyStatementError::BadKeys(why.to_string()));
    if keys.is_empty() {
        return bad("there are none");
    }
    for key in keys {
        let jwk = Jwk::deserialize(key).map_err(|e| KeyStatementError::BadKeys(e.to_string()))?;
        if !matches!(jwk.algorithm, AlgorithmParameters::RSA(_))
            || jwk.common.public_key_use != Some(PublicKeyUse::Signature)
        {
            return bad("one is no RSA signing key");
        }
        if jwk.common.key_id.as_deref() != Some(jwk.thumbprint(ThumbprintHash::SHA256).as_str()) {
            return bad("one is not named by its thumbprint");
        }
    }
    Ok(())
}
