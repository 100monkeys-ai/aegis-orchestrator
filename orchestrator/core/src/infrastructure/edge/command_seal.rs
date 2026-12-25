// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The controller's seal on an edge command (zaru ITEM-1480)
//!
//! An edge daemon admits an `InvokeToolCommand` only under the controller's
//! seal, verified against the keys the daemon pinned when it enrolled, and
//! refuses every command it cannot verify: fail closed. Jeshua's answer to
//! Q-53 (2026-12-22): "Whatever properly SEALs." ADR-167 D1: a call between
//! AEGIS's parts carries a token its receiver verifies against the SEAL
//! issuer's published key. ADR-035's Addendum (ADR-117) and ADR-117 "Local
//! SecurityContext Enforcement on Edge": the inner envelope is verified on
//! the edge daemon before dispatch.
//!
//! **The seal.** An RS256 JWS signed with the SEAL issuer key (the key that
//! signs SEAL security tokens, `AEGIS_SEAL_PRIVATE_KEY`, the same on every
//! node holding it), header `typ` [`EDGE_COMMAND_TYP`] and `kid` the key's
//! RFC 7638 thumbprint, carried in the inner `SealEnvelope.signature`. Its
//! claims ([`EdgeCommandClaims`]) bind the command to one edge (`aud`
//! `edge:<node id>`), one command (`jti`, the command id) and what it runs:
//! the tenant, the security context, the tool, and the SHA-256 of the
//! protobuf encoding of its args and of the inner envelope with its
//! signature emptied. It lives [`EDGE_COMMAND_SEAL_LIFETIME_SECONDS`].
//!
//! **The pin.** At `ChallengeNode` the controller answers, in the response
//! metadata [`CONTROLLER_KEYS_METADATA`], the issuer's JWKS with the issuer
//! under `iss` ([`EdgeCommandSigner::pinned_keys_document`]), base64url
//! encoded. A relay, which holds no key, answers the document core publishes
//! (`controller_keys`, zaru ITEM-1864).
//! `aegis edge enroll` writes it to [`CONTROLLER_KEYS_FILE`] in the
//! edge's state directory. An edge with no such file runs what it is
//! sent without checking its seal, and says so, until it is given the keys
//! (zaru ITEM-1864); [`verify_command`] itself refuses without them.
//!
//! **What the edge checks** ([`verify_command`]): the pinned keys are
//! readable; the envelope carries a seal; it is a JWS of `typ`
//! [`EDGE_COMMAND_TYP`] and `alg` RS256 whose `kid` is pinned; the signature
//! verifies; `iss` is the pinned issuer, `aud` this edge, `exp` not passed;
//! and every bound field equals the command's. The daemon then admits each
//! `jti` once ([`ReplayGuard`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use base64::Engine;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use prost::Message;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::infrastructure::aegis_cluster_proto::{InvokeToolCommand, SealEnvelope};
use crate::infrastructure::seal::signature::SecurityTokenIssuer;

/// The JWS `typ` of a controller's edge-command seal: it keeps the seal and
/// any other token the SEAL issuer key signs from being presented as each
/// other.
pub const EDGE_COMMAND_TYP: &str = "aegis-edge-command+jwt";

/// How long a seal is valid after the controller signs it, in seconds. The
/// edge checks it when the command arrives, so this covers transit and
/// clock skew only, with [`EDGE_COMMAND_SEAL_LEEWAY_SECONDS`] on top.
pub const EDGE_COMMAND_SEAL_LIFETIME_SECONDS: i64 = 60;

/// How long after its `exp` a seal still verifies, in seconds: an edge's
/// clock may be ahead. A command id is remembered until then.
pub const EDGE_COMMAND_SEAL_LEEWAY_SECONDS: u32 = 60;

/// The `ChallengeNode` response metadata carrying the controller's pinned
/// keys document, base64url without padding.
pub const CONTROLLER_KEYS_METADATA: &str = "aegis-controller-keys";

/// The file in an edge's state directory holding the pinned keys document.
pub const CONTROLLER_KEYS_FILE: &str = "controller.jwks";

/// The claims of a controller's edge-command seal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeCommandClaims {
    /// The SEAL issuer, as its security tokens name it.
    pub iss: String,
    /// `edge:<node id>`: the one edge the command is for.
    pub aud: String,
    /// The command id.
    pub jti: String,
    pub iat: i64,
    pub exp: i64,
    /// The inner envelope's tenant.
    pub tid: String,
    /// The command's security context name.
    pub scn: String,
    /// The command's tool name.
    pub tool: String,
    /// SHA-256 (hex) of the protobuf encoding of the command's args.
    pub args: String,
    /// SHA-256 (hex) of the protobuf encoding of the inner envelope with its
    /// `signature` emptied.
    pub env: String,
}

/// The audience naming one edge.
pub fn edge_audience(node_id: &str) -> String {
    format!("edge:{node_id}")
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The digest a seal binds the command's args by.
pub fn args_digest(inv: &InvokeToolCommand) -> String {
    sha256_hex(
        &inv.args
            .as_ref()
            .map(|a| a.encode_to_vec())
            .unwrap_or_default(),
    )
}

/// The digest a seal binds the inner envelope by: its encoding with the
/// signature, which carries the seal itself, emptied.
pub fn envelope_digest(envelope: &SealEnvelope) -> String {
    let mut unsigned = envelope.clone();
    unsigned.signature = Vec::new();
    sha256_hex(&unsigned.encode_to_vec())
}

/// The claims sealing `inv` for the edge `node_id`, issued by `iss` at `now`
/// (seconds since the Unix epoch).
pub fn command_claims(
    inv: &InvokeToolCommand,
    node_id: &str,
    iss: &str,
    now: i64,
) -> EdgeCommandClaims {
    let envelope = inv.seal_envelope.clone().unwrap_or_default();
    EdgeCommandClaims {
        iss: iss.to_string(),
        aud: edge_audience(node_id),
        jti: inv.command_id.clone(),
        iat: now,
        exp: now + EDGE_COMMAND_SEAL_LIFETIME_SECONDS,
        tid: envelope.tenant_id.clone(),
        scn: inv.security_context_name.clone(),
        tool: inv.tool_name.clone(),
        args: args_digest(inv),
        env: envelope_digest(&envelope),
    }
}

/// The id of the command an envelope's seal is for, or `None` when it carries
/// no controller seal. A relay reads it to pass the command on under the id
/// core gave it (zaru ITEM-1864). Nothing is verified here: the edge does.
pub fn sealed_command_id(envelope: &SealEnvelope) -> Option<uuid::Uuid> {
    #[derive(Deserialize)]
    struct Id {
        jti: uuid::Uuid,
    }
    let token = std::str::from_utf8(&envelope.signature).ok()?;
    let header = jsonwebtoken::decode_header(token).ok()?;
    if header.typ.as_deref() != Some(EDGE_COMMAND_TYP) {
        return None;
    }
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1)?)
        .ok()?;
    serde_json::from_slice::<Id>(&claims).ok().map(|id| id.jti)
}

/// A pinned keys document as the `ChallengeNode` response metadata carries
/// it: base64url without padding.
pub fn keys_metadata(document: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(document)
}

/// Seals edge commands with the SEAL issuer key, and answers the keys an
/// edge pins at enrolment.
pub struct EdgeCommandSigner {
    issuer: Arc<SecurityTokenIssuer>,
}

impl EdgeCommandSigner {
    pub fn new(issuer: Arc<SecurityTokenIssuer>) -> Self {
        Self { issuer }
    }

    /// The document an edge pins: the issuer's JWKS with the issuer's origin
    /// under `iss`.
    pub fn pinned_keys_document(&self) -> String {
        let mut doc = self.issuer.jwks();
        doc["iss"] = serde_json::Value::String(self.issuer.issuer().to_string());
        doc.to_string()
    }

    /// [`Self::pinned_keys_document`] as the `ChallengeNode` response
    /// metadata carries it: base64url without padding.
    pub fn pinned_keys_metadata(&self) -> String {
        keys_metadata(&self.pinned_keys_document())
    }

    /// Seal `inv` for the edge `node_id`: the seal replaces the inner
    /// envelope's `signature` (an envelope is added when the command has
    /// none, so the edge refuses it as an empty envelope, not as unsealed).
    pub fn seal(&self, inv: &mut InvokeToolCommand, node_id: &str) -> anyhow::Result<()> {
        let claims = command_claims(
            inv,
            node_id,
            self.issuer.issuer(),
            chrono::Utc::now().timestamp(),
        );
        let jws = self.issuer.sign_typed(EDGE_COMMAND_TYP, &claims)?;
        inv.seal_envelope
            .get_or_insert_with(SealEnvelope::default)
            .signature = jws.into_bytes();
        Ok(())
    }
}

/// Why an edge refuses a command's seal.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandSealError {
    #[error("this edge has no pinned controller key; if it never had one, it takes one when it next renews its token")]
    NoPinnedKey,
    #[error("this edge's pinned controller keys are unreadable: {0}")]
    BadPinnedKeys(String),
    #[error("the command carries no controller seal")]
    Unsealed,
    #[error("the command's controller seal does not verify: {0}")]
    Invalid(String),
    #[error("the command's controller seal does not cover its {0}")]
    Mismatch(&'static str),
    #[error("the command was already admitted")]
    Replayed,
}

/// The issuer and the keys of a pinned keys document.
fn read_keys_document(document: &str) -> Result<(String, JwkSet), CommandSealError> {
    let doc: serde_json::Value = serde_json::from_str(document)
        .map_err(|e| CommandSealError::BadPinnedKeys(e.to_string()))?;
    let iss = doc
        .get("iss")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CommandSealError::BadPinnedKeys("no iss".to_string()))?
        .to_string();
    let keys: JwkSet =
        serde_json::from_value(doc).map_err(|e| CommandSealError::BadPinnedKeys(e.to_string()))?;
    Ok((iss, keys))
}

/// Whether `document` can be pinned: it names an issuer and at least one key.
pub fn check_keys_document(document: &str) -> Result<(), CommandSealError> {
    let (_, keys) = read_keys_document(document)?;
    if keys.keys.is_empty() {
        return Err(CommandSealError::BadPinnedKeys("no keys".to_string()));
    }
    Ok(())
}

/// Verify the controller's seal on `inv` for this edge, `node_id`, against
/// `pinned`, the pinned keys document (`None` when the edge has none).
/// Answers the seal's claims; the caller admits each `jti` once.
pub fn verify_command(
    pinned: Option<&str>,
    node_id: &str,
    inv: &InvokeToolCommand,
) -> Result<EdgeCommandClaims, CommandSealError> {
    let pinned = pinned
        .filter(|p| !p.trim().is_empty())
        .ok_or(CommandSealError::NoPinnedKey)?;
    let (iss, keys) = read_keys_document(pinned)?;

    let envelope = inv
        .seal_envelope
        .as_ref()
        .ok_or(CommandSealError::Unsealed)?;
    if envelope.signature.is_empty() {
        return Err(CommandSealError::Unsealed);
    }
    let token = std::str::from_utf8(&envelope.signature)
        .map_err(|_| CommandSealError::Invalid("the seal is not a JWS".to_string()))?;
    let header =
        jsonwebtoken::decode_header(token).map_err(|e| CommandSealError::Invalid(e.to_string()))?;
    if header.typ.as_deref() != Some(EDGE_COMMAND_TYP) {
        return Err(CommandSealError::Invalid(format!(
            "typ is not {EDGE_COMMAND_TYP}"
        )));
    }
    if header.alg != Algorithm::RS256 {
        return Err(CommandSealError::Invalid("alg is not RS256".to_string()));
    }
    let kid = header
        .kid
        .ok_or_else(|| CommandSealError::Invalid("no kid".to_string()))?;
    let jwk = keys
        .find(&kid)
        .ok_or_else(|| CommandSealError::Invalid("its key is not the pinned one".to_string()))?;
    let key =
        DecodingKey::from_jwk(jwk).map_err(|e| CommandSealError::BadPinnedKeys(e.to_string()))?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.leeway = EDGE_COMMAND_SEAL_LEEWAY_SECONDS.into();
    validation.set_required_spec_claims(&["exp", "iss", "aud"]);
    validation.set_issuer(&[iss.as_str()]);
    validation.set_audience(&[edge_audience(node_id)]);
    let claims = jsonwebtoken::decode::<EdgeCommandClaims>(token, &key, &validation)
        .map_err(|e| CommandSealError::Invalid(e.to_string()))?
        .claims;

    if claims.jti != inv.command_id {
        return Err(CommandSealError::Mismatch("command id"));
    }
    if claims.tid != envelope.tenant_id {
        return Err(CommandSealError::Mismatch("tenant"));
    }
    if claims.scn != inv.security_context_name {
        return Err(CommandSealError::Mismatch("security context"));
    }
    if claims.tool != inv.tool_name {
        return Err(CommandSealError::Mismatch("tool"));
    }
    if claims.args != args_digest(inv) {
        return Err(CommandSealError::Mismatch("args"));
    }
    if claims.env != envelope_digest(envelope) {
        return Err(CommandSealError::Mismatch("inner envelope"));
    }
    Ok(claims)
}

/// The command ids an edge has admitted, each kept until its seal no longer
/// verifies, so a sealed command is run at most once.
#[derive(Default)]
pub struct ReplayGuard {
    seen: Mutex<HashMap<String, i64>>,
}

impl ReplayGuard {
    /// Record `jti` for as long as a seal that ends at `exp` verifies. False
    /// when it is already recorded and its seal still does.
    pub fn admit(&self, jti: &str, exp: i64, now: i64) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        seen.retain(|_, until| *until >= now);
        if seen.contains_key(jti) {
            return false;
        }
        let until = exp.saturating_add(EDGE_COMMAND_SEAL_LEEWAY_SECONDS.into());
        seen.insert(jti.to_string(), until);
        true
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::domain::node_config::SealConfig;

    // The test key `infrastructure::seal::signature`'s tests use: never in
    // production.
    const TEST_RSA_PRIVATE_PEM: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAmWtpvUNARl+B9DenjbtDMcwfwkX4k7xYgkbLBJ7ON2VUPEfx\nHfOe50KqxX6AJzvHIaEWyOPM/J4YYIzO12nNzjKRElPSp5PDDigKYJePhxPl1bQn\nrY2A/L1GaVWx2rDjZqtldjJiuOI6CdsDT+GF+Twd1O4H2OMhYk6iATQqGzJQxKnd\nHEMdQqFa2NhDpuyEl9xhcUUVUboQR0+a8hfdoNTqhedK2ImTQ0JDFwt5e1c/XCLT\nj5PWfKJeHxqBYrt2hPgo8fjE0S6BX2fCOqUQ//4kPyI0ik5AZAOZ0o2RSEZn0Gei\nW3HiUl0kIMDuIMD12AMjzN5ePcHcl39zq96syQIDAQABAoIBAAEnNkNJUYPRDSzj\n6N6BEZeAp5WrVdIEhQLiR0dJXqhJ/4qD+CkWzpr2J0Lv6qmXIqYaLub+UzqqJBgp\nFdGIsFyK9T6egbTnilWcitSEXqM0zMdltix03/PQE4y+5bo/FkAvT3EEe5Kx4o8/\n64SDhqjwM3e/eRGRAJQVzOuiAIB5oy2JdDxa0JZXHU8ilKahu2GjpBAGajLD5T17\nZjHKsIfLJAQSqfxfCMnBIhqLVlUuWDoEIoBKv6bGHC7D6ElxvZRpb9JFuuigs/l5\n8rg+R7bv+7Uz9P0FVyyLFRt5puQJa1SuwgHhfK0KDnssWbeJhVXvmeSa3Z2cl0Wp\nbWT/XgECgYEA0iCyFhn3hnLlXBJHZGlTm/6qJpcSX9fIoLKMm1/GEXHJqSqyhWdE\nC7vJOkySHbNQ36sxxI+P2DteaEZMMwimzNFmw7Em1g334eTmXAhr/1qrFWzjysTN\nJWlsDfh7uDg/RO52P0kK723uvIrh82lf5Dva3wt99TH/R3TzLKXNbEsCgYEAuul/\nbE4glHKI9v4OZowrhBMnNCjpHMzS0aMLKpsu07ZVPn1HKnqxtt4IioiHQ9O0UcV6\nbXSYLhf42VxJYZ4xQ7uDGeB0Z84Pkd+d1S7ughV7QgweaIHmfAQAg+iSolOlcvyz\nM58zShVXiSaqzNp75Ai1tjkbuo/HWgLwvIDydrsCgYEAkwQXNYlzepkWykVrt+BN\nhD44lAls7KvQDkb+Q5NNxFTFkFt0TgwDOuZnEygRr0APnH5tsqXzMYnQMsrEc4xh\nD7qO2OowTuG1BlKdrdSioyWvv6zQ78Sj98H7vQaWoTyRX8wr5XlYck6LE1VkY2bd\nlZUfPKEQvqX9guRbY2iaAmMCgYA5Ptpv6V3BGXMpcpYmgjexs8wGBaGf2HuZCT6a\nRf0JioaBJQ1uzTUwtMAY7ce/1k8b3EeqzlLtixoEOGehJjogbIWynzQHtuy92KcW\na9FQthOSHvQRPffBc9hUjh6a6NN7bDnWTaP/xJmSv+z/4MqhBKnirYr4kKCVyODC\nWxvnkQKBgQDAL4bBoWRBtJJHLmMMgweY421W497kl4BvAiur36WT99fknp5ktqRU\nPxTp4+a+lU1gc393kfJvUeIVYX1vJs0tS+YkNVpCrC5hBmVaemd5Vav1q13+/sZ/\ncpc0iRy0EDCDXsAbf/guJdqShW1x1cB1moHFiM+8FsM80SsAZavjnQ==\n-----END RSA PRIVATE KEY-----";

    pub(crate) fn pem() -> String {
        TEST_RSA_PRIVATE_PEM.to_string()
    }

    fn command() -> InvokeToolCommand {
        InvokeToolCommand {
            command_id: "c-1".into(),
            security_context_name: "host-admin".into(),
            seal_envelope: Some(SealEnvelope {
                user_security_token: "h.p.s".into(),
                tenant_id: "t-1".into(),
                security_context_name: "host-admin".into(),
                payload: None,
                signature: vec![],
            }),
            tool_name: "host.facts".into(),
            args: None,
            deadline: None,
        }
    }

    #[test]
    fn a_sealed_command_verifies_and_a_changed_one_does_not() {
        let issuer = Arc::new(
            SecurityTokenIssuer::new(&pem(), "https://c.example", &SealConfig::default()).unwrap(),
        );
        let signer = EdgeCommandSigner::new(issuer);
        let doc = signer.pinned_keys_document();
        let mut inv = command();
        signer.seal(&mut inv, "n-1").unwrap();
        let claims = verify_command(Some(&doc), "n-1", &inv).unwrap();
        assert_eq!(claims.jti, "c-1");
        assert_eq!(claims.aud, "edge:n-1");

        assert!(matches!(
            verify_command(Some(&doc), "n-2", &inv),
            Err(CommandSealError::Invalid(_))
        ));
        assert_eq!(
            verify_command(None, "n-1", &inv),
            Err(CommandSealError::NoPinnedKey)
        );
        let mut changed = inv.clone();
        changed.tool_name = "cmd.run".into();
        assert_eq!(
            verify_command(Some(&doc), "n-1", &changed),
            Err(CommandSealError::Mismatch("tool"))
        );
        let mut unsealed = command();
        unsealed.command_id = "c-2".into();
        assert_eq!(
            verify_command(Some(&doc), "n-1", &unsealed),
            Err(CommandSealError::Unsealed)
        );
    }

    #[test]
    fn the_pinned_keys_metadata_decodes_to_the_document() {
        let issuer = Arc::new(
            SecurityTokenIssuer::new(&pem(), "https://c.example", &SealConfig::default()).unwrap(),
        );
        let signer = EdgeCommandSigner::new(issuer);
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(signer.pinned_keys_metadata())
            .unwrap();
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            signer.pinned_keys_document()
        );
        let doc: serde_json::Value = serde_json::from_str(&signer.pinned_keys_document()).unwrap();
        assert_eq!(doc["iss"], "https://c.example");
        assert_eq!(doc["keys"].as_array().map(Vec::len), Some(1));
    }

    /// A seal verifies for the leeway after its `exp`, and its command id is
    /// remembered as long.
    #[test]
    fn a_command_id_is_admitted_once_for_as_long_as_its_seal_verifies() {
        let guard = ReplayGuard::default();
        assert!(guard.admit("c-1", 100, 50));
        for now in [60, 100, 101, 160] {
            assert!(!guard.admit("c-1", 100, now), "again at {now}");
        }
        assert!(guard.admit("c-1", 200, 161));
    }

    /// The end the guard relies on: past `exp` and the leeway, no seal
    /// verifies.
    #[test]
    fn a_seal_verifies_until_its_leeway_ends_and_no_longer() {
        let issuer =
            SecurityTokenIssuer::new(&pem(), "https://c.example", &SealConfig::default()).unwrap();
        let signer = EdgeCommandSigner::new(Arc::new(issuer));
        let doc = signer.pinned_keys_document();
        let verified = |age: i64| {
            let mut inv = command();
            let now = chrono::Utc::now().timestamp();
            let claims = command_claims(&inv, "n-1", "https://c.example", now - age);
            let jws = signer.issuer.sign_typed(EDGE_COMMAND_TYP, &claims).unwrap();
            inv.seal_envelope.as_mut().unwrap().signature = jws.into_bytes();
            verify_command(Some(&doc), "n-1", &inv).is_ok()
        };
        // Signed 60 s for, with 60 s of leeway; 10 s spared for a slow run.
        assert!(verified(110));
        assert!(!verified(130));
    }
}
