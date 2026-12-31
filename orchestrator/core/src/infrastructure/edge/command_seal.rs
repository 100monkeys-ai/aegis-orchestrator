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
//! edge's state directory. An edge with no such file takes the
//! keys when it next renews its token (zaru ITEM-1864); [`verify_command`]
//! itself refuses without them.
//!
//! **What the edge checks** ([`verify_command`]): the pinned keys are
//! readable; the envelope carries a seal; it is a JWS of `typ`
//! [`EDGE_COMMAND_TYP`] and `alg` RS256 whose `kid` is pinned; the signature
//! verifies; `iss` is the pinned issuer, `aud` this edge, `exp` not passed;
//! and every bound field equals the command's. The daemon then admits each
//! `jti` once, across restarts ([`ReplayGuard`]).
//!
//! **A cancel is sealed too** (zaru ITEM-819): it stops a running command, so
//! it is a controller command like the one it names. Its seal is a JWS of its
//! own `typ`, [`EDGE_CANCEL_TYP`], in `CancelCommand.seal`, checked the same
//! way ([`verify_cancel`]). It is not admitted once only, because cancelling
//! a command twice does what cancelling it once does.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use prost::Message;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::infrastructure::aegis_cluster_proto::{CancelCommand, InvokeToolCommand, SealEnvelope};
use crate::infrastructure::seal::signature::SecurityTokenIssuer;

/// The JWS `typ` of a controller's edge-command seal: it keeps the seal and
/// any other token the SEAL issuer key signs from being presented as each
/// other.
pub const EDGE_COMMAND_TYP: &str = "aegis-edge-command+jwt";

/// The JWS `typ` of the seal on a cancel, so that neither seal passes for the
/// other.
pub const EDGE_CANCEL_TYP: &str = "aegis-edge-cancel+jwt";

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

/// The response metadata carrying the key statement beside the keys document,
/// as core signed it (zaru ITEM-2138).
pub const CONTROLLER_KEY_STATEMENT_METADATA: &str = "aegis-controller-key-statement";

/// The file in an edge's state directory holding the pinned keys document.
pub const CONTROLLER_KEYS_FILE: &str = "controller.jwks";

/// The file in an edge's state directory holding the ids of the commands it
/// admitted.
pub const USED_COMMANDS_FILE: &str = "commands.used";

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

/// The claims of the controller's seal on a cancel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeCancelClaims {
    /// The SEAL issuer, as its security tokens name it.
    pub iss: String,
    /// `edge:<node id>`: the one edge the cancel is for.
    pub aud: String,
    /// The id of the command it cancels.
    pub jti: String,
    pub iat: i64,
    pub exp: i64,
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

    /// The statement an edge changes its pinned keys by, at `now` (seconds
    /// since the Unix epoch): the one the issuer publishes with its keys.
    pub async fn key_statement(&self, now: i64) -> anyhow::Result<String> {
        let published = self.issuer.published_jwks(now).await?;
        published[crate::infrastructure::seal::key_statement::KEY_STATEMENT_MEMBER]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("the issuer publishes no key statement"))
    }

    /// Seal `inv` for the edge `node_id`: the seal replaces the inner
    /// envelope's `signature` (an envelope is added when the command has
    /// none, so the edge refuses it as an empty envelope, not as unsealed).
    pub async fn seal(&self, inv: &mut InvokeToolCommand, node_id: &str) -> anyhow::Result<()> {
        let claims = command_claims(
            inv,
            node_id,
            self.issuer.issuer(),
            chrono::Utc::now().timestamp(),
        );
        let jws = self.issuer.sign_typed(EDGE_COMMAND_TYP, &claims).await?;
        inv.seal_envelope
            .get_or_insert_with(SealEnvelope::default)
            .signature = jws.into_bytes();
        Ok(())
    }

    /// The sealed cancel of `command_id` on the edge `node_id`.
    pub async fn cancel(&self, command_id: &str, node_id: &str) -> anyhow::Result<CancelCommand> {
        let now = chrono::Utc::now().timestamp();
        let claims = EdgeCancelClaims {
            iss: self.issuer.issuer().to_string(),
            aud: edge_audience(node_id),
            jti: command_id.to_string(),
            iat: now,
            exp: now + EDGE_COMMAND_SEAL_LIFETIME_SECONDS,
        };
        Ok(CancelCommand {
            command_id: command_id.to_string(),
            seal: self
                .issuer
                .sign_typed(EDGE_CANCEL_TYP, &claims)
                .await?
                .into_bytes(),
        })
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
    #[error("this edge cannot tell whether the command was already admitted, so it did not run; send it again in a minute")]
    MayBeUsed,
    #[error("the command did not run, because this edge could not record its id: {0}")]
    NotRecorded(String),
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

/// The claims of `seal`, a controller's seal of `typ` for this edge,
/// `node_id`, verified against `pinned`, the pinned keys document (`None`
/// when the edge has none).
pub(super) fn open_seal<C: serde::de::DeserializeOwned>(
    pinned: Option<&str>,
    node_id: &str,
    seal: &[u8],
    typ: &str,
) -> Result<C, CommandSealError> {
    let pinned = pinned
        .filter(|p| !p.trim().is_empty())
        .ok_or(CommandSealError::NoPinnedKey)?;
    let (iss, keys) = read_keys_document(pinned)?;

    if seal.is_empty() {
        return Err(CommandSealError::Unsealed);
    }
    let token = std::str::from_utf8(seal)
        .map_err(|_| CommandSealError::Invalid("the seal is not a JWS".to_string()))?;
    let header =
        jsonwebtoken::decode_header(token).map_err(|e| CommandSealError::Invalid(e.to_string()))?;
    if header.typ.as_deref() != Some(typ) {
        return Err(CommandSealError::Invalid(format!("typ is not {typ}")));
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
    Ok(jsonwebtoken::decode::<C>(token, &key, &validation)
        .map_err(|e| CommandSealError::Invalid(e.to_string()))?
        .claims)
}

/// Verify the controller's seal on `cancel` for this edge, `node_id`, against
/// `pinned`, the pinned keys document (`None` when the edge has none).
pub fn verify_cancel(
    pinned: Option<&str>,
    node_id: &str,
    cancel: &CancelCommand,
) -> Result<(), CommandSealError> {
    let claims: EdgeCancelClaims = open_seal(pinned, node_id, &cancel.seal, EDGE_CANCEL_TYP)?;
    if claims.jti != cancel.command_id {
        return Err(CommandSealError::Mismatch("command id"));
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
    let seal = inv
        .seal_envelope
        .as_ref()
        .map(|e| e.signature.as_slice())
        .unwrap_or_default();
    let claims: EdgeCommandClaims = open_seal(pinned, node_id, seal, EDGE_COMMAND_TYP)?;
    let envelope = inv
        .seal_envelope
        .as_ref()
        .ok_or(CommandSealError::Unsealed)?;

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

/// What a [`ReplayGuard`] keeps on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct UsedCommands {
    /// No seal that ends at or before this is admitted: the last end of the
    /// ids that left the record, or of what an earlier record may have held.
    ended: i64,
    /// Each id admitted, with the last second its seal verifies.
    ids: BTreeMap<String, i64>,
}

/// The command ids an edge has admitted, each kept until its seal no longer
/// verifies, so a sealed command is run at most once, whether or not the
/// daemon restarts in between.
///
/// The record is a file of the edge's state directory. An id is on disk
/// before its command runs; one that cannot be put there is not admitted.
/// An id leaves the record when its seal has ended, and from then on every
/// seal that ends no later is refused, so a clock set back brings none back.
///
/// One guard per file: it reads the file once, when it is made.
pub struct ReplayGuard {
    file: PathBuf,
    used: Mutex<UsedCommands>,
}

impl ReplayGuard {
    /// The guard whose record is `file`, for a daemon that starts at `now`.
    ///
    /// Where the record is missing, damaged or cannot be read, any earlier
    /// command may have been admitted. The guard then admits only what is
    /// sealed more than [`EDGE_COMMAND_SEAL_LEEWAY_SECONDS`] after `now`, as
    /// the controller's clock may be ahead by that much.
    pub fn in_file(file: PathBuf, now: i64) -> Self {
        let used = read_used(&file).unwrap_or_else(|why| {
            tracing::warn!(
                file = %file.display(),
                why = %why,
                "this edge has no usable record of the commands it admitted; it refuses every \
                 command sealed before the next minute has passed"
            );
            let leeway = i64::from(EDGE_COMMAND_SEAL_LEEWAY_SECONDS);
            UsedCommands {
                ended: now + leeway + EDGE_COMMAND_SEAL_LIFETIME_SECONDS + leeway,
                ids: BTreeMap::new(),
            }
        });
        Self {
            file,
            used: Mutex::new(used),
        }
    }

    /// Record `jti` for as long as a seal that ends at `exp` verifies, then
    /// admit its command. Refused when it is recorded already, when its seal
    /// is one the record no longer covers, and when it cannot be recorded.
    pub fn admit(&self, jti: &str, exp: i64, now: i64) -> Result<(), CommandSealError> {
        let mut used = self.used.lock().unwrap_or_else(|p| p.into_inner());
        let mut next = used.clone();
        let mut ended = next.ended;
        next.ids.retain(|_, until| {
            let verifies = *until >= now;
            if !verifies {
                ended = ended.max(*until);
            }
            verifies
        });
        next.ended = ended;

        if next.ids.contains_key(jti) {
            return Err(CommandSealError::Replayed);
        }
        let until = exp.saturating_add(EDGE_COMMAND_SEAL_LEEWAY_SECONDS.into());
        if until <= next.ended {
            return Err(CommandSealError::MayBeUsed);
        }
        next.ids.insert(jti.to_string(), until);
        write_used(&self.file, &next).map_err(|e| CommandSealError::NotRecorded(e.to_string()))?;
        *used = next;
        Ok(())
    }
}

fn read_used(file: &Path) -> Result<UsedCommands, String> {
    let text = std::fs::read(file).map_err(|e| e.to_string())?;
    serde_json::from_slice(&text).map_err(|e| e.to_string())
}

/// Replace `file` with `used`, readable by its owner alone, and on disk when
/// this answers. A power cut leaves the old record or the new one, whole.
fn write_used(file: &Path, used: &UsedCommands) -> std::io::Result<()> {
    let contents = serde_json::to_vec(used)?;
    let partial = file.with_extension("partial");
    let written = write_partial(&partial, &contents).and_then(|()| std::fs::rename(&partial, file));
    if written.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    written?;
    sync_parent(file)
}

fn write_partial(partial: &Path, contents: &[u8]) -> std::io::Result<()> {
    // One an earlier daemon left may have another mode.
    match std::fs::remove_file(partial) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(partial)?;
    out.write_all(contents)?;
    out.sync_all()
}

/// Put the name of `file` on disk, where its file system can.
#[cfg(unix)]
fn sync_parent(file: &Path) -> std::io::Result<()> {
    use std::io::ErrorKind::{InvalidInput, Unsupported};
    let Some(dir) = file.parent() else {
        return Ok(());
    };
    match std::fs::File::open(dir)?.sync_all() {
        Err(e) if matches!(e.kind(), InvalidInput | Unsupported) => Ok(()),
        synced => synced,
    }
}
#[cfg(not(unix))]
fn sync_parent(_file: &Path) -> std::io::Result<()> {
    Ok(())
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

    /// A controller's signer for tests elsewhere in the crate.
    pub(crate) fn test_signer() -> Arc<EdgeCommandSigner> {
        let issuer = SecurityTokenIssuer::new(&pem(), "https://c.example", &SealConfig::default());
        Arc::new(EdgeCommandSigner::new(Arc::new(issuer.unwrap())))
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

    #[tokio::test]
    async fn a_sealed_command_verifies_and_a_changed_one_does_not() {
        let issuer = Arc::new(
            SecurityTokenIssuer::new(&pem(), "https://c.example", &SealConfig::default()).unwrap(),
        );
        let signer = EdgeCommandSigner::new(issuer);
        let doc = signer.pinned_keys_document();
        let mut inv = command();
        signer.seal(&mut inv, "n-1").await.unwrap();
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

    /// zaru ITEM-819: a cancel verifies for the one edge and the one command
    /// it was sealed for, and no other seal passes for a cancel's.
    #[tokio::test]
    async fn a_cancel_verifies_only_for_its_edge_and_its_command() {
        let issuer = Arc::new(
            SecurityTokenIssuer::new(&pem(), "https://c.example", &SealConfig::default()).unwrap(),
        );
        let signer = EdgeCommandSigner::new(issuer);
        let doc = signer.pinned_keys_document();
        let sealed = signer.cancel("c-1", "n-1").await.unwrap();
        assert_eq!(verify_cancel(Some(&doc), "n-1", &sealed), Ok(()));

        assert_eq!(
            verify_cancel(None, "n-1", &sealed),
            Err(CommandSealError::NoPinnedKey)
        );
        assert!(matches!(
            verify_cancel(Some(&doc), "n-2", &sealed),
            Err(CommandSealError::Invalid(_))
        ));
        let another = CancelCommand {
            command_id: "c-2".into(),
            ..sealed.clone()
        };
        assert_eq!(
            verify_cancel(Some(&doc), "n-1", &another),
            Err(CommandSealError::Mismatch("command id"))
        );
        let unsealed = CancelCommand {
            command_id: "c-1".into(),
            ..CancelCommand::default()
        };
        assert_eq!(
            verify_cancel(Some(&doc), "n-1", &unsealed),
            Err(CommandSealError::Unsealed)
        );

        // The seal on the command itself does not cancel it, nor the reverse.
        let mut inv = command();
        signer.seal(&mut inv, "n-1").await.unwrap();
        let borrowed = CancelCommand {
            command_id: "c-1".into(),
            seal: inv.seal_envelope.as_ref().unwrap().signature.clone(),
        };
        assert!(matches!(
            verify_cancel(Some(&doc), "n-1", &borrowed),
            Err(CommandSealError::Invalid(_))
        ));
        inv.seal_envelope.as_mut().unwrap().signature = sealed.seal;
        assert!(matches!(
            verify_command(Some(&doc), "n-1", &inv),
            Err(CommandSealError::Invalid(_))
        ));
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
        let dir = tempfile::tempdir().unwrap();
        let guard = ReplayGuard::in_file(kept(dir.path()), 0);
        assert_eq!(guard.admit("c-1", 100, 50), Ok(()));
        for now in [60, 100, 101, 160] {
            assert_eq!(
                guard.admit("c-1", 100, now),
                Err(CommandSealError::Replayed),
                "again at {now}"
            );
        }
        assert_eq!(guard.admit("c-1", 200, 161), Ok(()));
    }

    /// The path of a record in `dir` that holds no id yet.
    fn kept(dir: &Path) -> PathBuf {
        let file = dir.join(USED_COMMANDS_FILE);
        std::fs::write(&file, r#"{"ended":0,"ids":{}}"#).unwrap();
        file
    }

    #[test]
    fn a_command_id_is_admitted_once_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = kept(dir.path());
        let before = ReplayGuard::in_file(file.clone(), 50);
        assert_eq!(before.admit("c-1", 100, 50), Ok(()));
        drop(before);
        let after = ReplayGuard::in_file(file, 55);
        assert_eq!(after.admit("c-1", 100, 55), Err(CommandSealError::Replayed));
        assert_eq!(after.admit("c-2", 100, 55), Ok(()));
    }

    /// With no record it can use, an edge admits what was sealed more than a
    /// minute after it started, and nothing sealed earlier.
    #[test]
    fn an_edge_without_a_usable_record_admits_only_later_seals() {
        let start = 1_000;
        for record in [None, Some(""), Some("{"), Some("{}"), Some("[1]")] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(USED_COMMANDS_FILE);
            if let Some(text) = record {
                std::fs::write(&file, text).unwrap();
            }
            let guard = ReplayGuard::in_file(file.clone(), start);
            for sealed_at in [start - 119, start - 1, start, start + 60] {
                let exp = sealed_at + EDGE_COMMAND_SEAL_LIFETIME_SECONDS;
                assert_eq!(
                    guard.admit("c-1", exp, start + 1),
                    Err(CommandSealError::MayBeUsed),
                    "{record:?}: sealed at {sealed_at}"
                );
            }
            let exp = start + 61 + EDGE_COMMAND_SEAL_LIFETIME_SECONDS;
            assert_eq!(guard.admit("c-2", exp, start + 61), Ok(()), "{record:?}");

            // The next start still knows it.
            let next = ReplayGuard::in_file(file, start + 62);
            assert_eq!(
                next.admit("c-1", start, start + 62),
                Err(CommandSealError::MayBeUsed)
            );
            assert_eq!(
                next.admit("c-2", exp, start + 62),
                Err(CommandSealError::Replayed)
            );
        }
    }

    /// An id leaves the record when its seal has ended. A clock set back
    /// does not bring that seal back.
    #[test]
    fn an_ended_seal_stays_refused_when_the_clock_is_set_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = kept(dir.path());
        let guard = ReplayGuard::in_file(file.clone(), 50);
        assert_eq!(guard.admit("c-1", 100, 50), Ok(()));
        assert_eq!(guard.admit("c-2", 300, 250), Ok(()));
        let record = std::fs::read_to_string(&file).unwrap();
        assert!(!record.contains("c-1"), "{record}");
        assert!(record.contains("c-2"), "{record}");

        let restarted = ReplayGuard::in_file(file, 60);
        for guard in [&guard, &restarted] {
            assert_eq!(
                guard.admit("c-1", 100, 60),
                Err(CommandSealError::MayBeUsed)
            );
            assert_eq!(guard.admit("c-2", 300, 60), Err(CommandSealError::Replayed));
        }
    }

    /// A command whose id cannot be put on disk is refused, each time.
    #[test]
    fn an_id_that_cannot_be_recorded_is_not_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(USED_COMMANDS_FILE);
        std::fs::create_dir(&file).unwrap();
        let guard = ReplayGuard::in_file(file.clone(), 0);
        for _ in 0..2 {
            assert!(matches!(
                guard.admit("c-1", 1_000, 950),
                Err(CommandSealError::NotRecorded(_))
            ));
        }
        // It did not run, so it may once its id can be recorded.
        std::fs::remove_dir(&file).unwrap();
        assert_eq!(guard.admit("c-1", 1_000, 950), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn the_record_is_for_the_daemons_user_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = kept(dir.path());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let guard = ReplayGuard::in_file(file.clone(), 50);
        assert_eq!(guard.admit("c-1", 100, 50), Ok(()));
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // Nothing else is left beside it.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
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
            let signed = signer.issuer.sign_typed(EDGE_COMMAND_TYP, &claims);
            let jws = futures::executor::block_on(signed).unwrap();
            inv.seal_envelope.as_mut().unwrap().signature = jws.into_bytes();
            verify_command(Some(&doc), "n-1", &inv).is_ok()
        };
        // Signed 60 s for, with 60 s of leeway; 10 s spared for a slow run.
        assert!(verified(110));
        assert!(!verified(130));
    }
}
