// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The controller keys an edge pinned (zaru ITEM-1480, ITEM-1864).
//!
//! An edge pins them when it enrols. One that enrolled before they existed
//! takes them once, at a token renewal.
//!
//! The edge keeps the document twice: [`CONTROLLER_KEYS_FILE`], which it
//! checks seals with, and [`CONTROLLER_KEYS_COPY_FILE`]. A keys file that is
//! missing or empty is restored from the copy, on the host ([`held`] has the
//! whole rule). The keys a controller offers replace none the edge has or had,
//! because the relay an edge enrolled at answers its renewals. What does
//! change them is a statement that one of the held keys has signed
//! ([`take_statement`], zaru ITEM-2138).

use anyhow::{Context, Result};
use std::path::Path;

use aegis_orchestrator_core::infrastructure::edge::command_seal::{
    check_keys_document, CONTROLLER_KEYS_FILE, CONTROLLER_KEY_STATEMENT_METADATA,
};
use aegis_orchestrator_core::infrastructure::seal::key_statement::{
    take_key_statement, KeyStatementError,
};

use super::grpc;

/// The file in an edge's state directory holding the second copy of its keys
/// document.
pub const CONTROLLER_KEYS_COPY_FILE: &str = "controller.jwks.held";

/// The file in an edge's state directory saying when its keys last came back
/// from the copy (RFC 3339). An enrolment removes it.
pub const CONTROLLER_KEYS_RESTORED_FILE: &str = "controller.jwks.restored";

/// What a controller offers beside its answer to an enrolment or a renewal.
#[derive(Debug, Clone, Default)]
pub struct Offer {
    /// Its keys document.
    pub keys: Option<String>,
    /// The statement an edge changes its pinned keys by (zaru ITEM-2138); a
    /// controller of an earlier release sends none.
    pub statement: Option<String>,
}

impl Offer {
    pub fn from_metadata(metadata: &tonic::metadata::MetadataMap) -> Self {
        Self {
            keys: super::handshake::controller_keys_from_metadata(metadata),
            statement: metadata
                .get(CONTROLLER_KEY_STATEMENT_METADATA)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
        }
    }

    /// The document an edge without keys pins at `now`: the keys, with the
    /// issue time of the statement that came with them, so that the edge takes
    /// no statement from before.
    pub fn to_pin(&self, now: i64) -> Option<String> {
        let keys = self.keys.as_deref()?;
        let Some(statement) = self.statement.as_deref() else {
            return Some(keys.to_string());
        };
        match take_key_statement(keys, statement, now) {
            Ok(document) => Some(document),
            Err(e) => {
                tracing::warn!(error = %e, "the key statement sent with the keys was not used");
                Some(keys.to_string())
            }
        }
    }
}

/// What became of the keys a controller offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offered {
    /// This edge had none and pinned these.
    Pinned,
    /// This edge has these already.
    Known,
    /// This edge pinned others and keeps them.
    Refused,
    /// The controller offered none.
    Nothing,
}

/// The text of one file of `state_dir`; `None` only when nothing is there. A
/// file that is there and cannot be read is an error, not an absence.
fn read(state_dir: &Path, name: &str) -> Result<Option<String>> {
    let path = state_dir.join(name);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => {}
    }
    std::fs::read_to_string(&path)
        .map(Some)
        .with_context(|| format!("read {}", path.display()))
}

/// The keys document this edge checks seals with (DEC-117, zaru ITEM-1864).
///
/// | keys file | copy | answer |
/// | --- | --- | --- |
/// | good | any | the keys file; a missing or broken copy is written again |
/// | missing or empty | good | the copy, and the keys file is restored |
/// | missing or empty | damaged | an error |
/// | empty | none | an error |
/// | damaged or unreadable | any | an error |
/// | missing | none | `None`: this edge was never given keys |
///
/// On an error the edge refuses every command until it is enrolled again.
pub fn held(state_dir: &Path) -> Result<Option<String>> {
    const AGAIN: &str = "enrol this edge again, without --keep-existing";
    let own = read(state_dir, CONTROLLER_KEYS_FILE).context(AGAIN)?;
    let copy = read(state_dir, CONTROLLER_KEYS_COPY_FILE);

    if let Some(document) = own.as_ref().filter(|d| !d.trim().is_empty()) {
        check_keys_document(document).context(AGAIN)?;
        if !matches!(&copy, Ok(Some(copy)) if check_keys_document(copy).is_ok()) {
            let path = state_dir.join(CONTROLLER_KEYS_COPY_FILE);
            if let Err(e) = grpc::atomic_write_secret(&path, document.as_bytes()) {
                tracing::warn!(
                    error = format!("{e:#}"),
                    "the controller's command keys were not copied"
                );
            }
        }
        return Ok(Some(document.clone()));
    }

    let Some(document) = copy.context(AGAIN)? else {
        anyhow::ensure!(
            own.is_none(),
            "the controller's command keys are gone and there is no copy; {AGAIN}"
        );
        return Ok(None);
    };
    check_keys_document(&document)
        .context("the copy of the controller's command keys")
        .context(AGAIN)?;
    tracing::warn!(
        "the controller's command keys were lost; this edge restores them from its copy"
    );
    let restored =
        grpc::atomic_write_secret(&state_dir.join(CONTROLLER_KEYS_FILE), document.as_bytes())
            .and_then(|()| {
                grpc::atomic_write_secret(
                    &state_dir.join(CONTROLLER_KEYS_RESTORED_FILE),
                    chrono::Utc::now().to_rfc3339().as_bytes(),
                )
            });
    if let Err(e) = restored {
        tracing::warn!(
            error = format!("{e:#}"),
            "restoring the controller's command keys did not finish; the copy is used"
        );
    }
    Ok(Some(document))
}

/// Write `document` in `state_dir`: the copy first, then the keys file. The
/// copy is on disk before the keys file is touched, so one of the two is
/// always whole.
fn store(state_dir: &Path, document: &str) -> Result<()> {
    grpc::atomic_write_secret(
        &state_dir.join(CONTROLLER_KEYS_COPY_FILE),
        document.as_bytes(),
    )
    .context("copy the controller's keys")?;
    grpc::atomic_write_secret(&state_dir.join(CONTROLLER_KEYS_FILE), document.as_bytes())
        .context("pin the controller's keys")
}

/// Pin `document` in `state_dir`: the copy first, then the keys file. Only an
/// enrolment, or the first pin of an edge that never had keys, may do this.
pub fn pin(state_dir: &Path, document: &str) -> Result<()> {
    check_keys_document(document)?;
    store(state_dir, document)?;
    match std::fs::remove_file(state_dir.join(CONTROLLER_KEYS_RESTORED_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).context("clear the record of restored keys")
        }
        _ => Ok(()),
    }
}

/// The RFC 7638 SHA-256 thumbprint of each key in `document`, computed from
/// the key itself, not read from its `kid`.
pub fn thumbprints(document: &str) -> Vec<String> {
    serde_json::from_str::<jsonwebtoken::jwk::JwkSet>(document)
        .map(|set| {
            set.keys
                .iter()
                .map(|key| key.thumbprint(jsonwebtoken::jwk::ThumbprintHash::SHA256))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether two keys documents name the same issuer and keys. The one an edge
/// keeps may also carry the time of a statement.
fn same_keys(one: &str, other: &str) -> bool {
    let read = |document: &str| {
        let document: serde_json::Value = serde_json::from_str(document).ok()?;
        Some((document["iss"].clone(), document["keys"].clone()))
    };
    read(one) == read(other)
}

/// Change the keys this edge holds to those `statement` names, when a key it
/// holds has signed it (DEC-117 CLAUSE-1269). Answers whether they are other
/// keys. An edge that never had keys has nothing to check a statement with and
/// takes none.
///
/// A statement of the keys this edge already has writes nothing, not even its
/// time: one comes with nearly every renewal. The time kept is that of the last
/// change, so whatever was stated before that change stays refused.
pub fn take_statement(state_dir: &Path, statement: &str, now: i64) -> Result<bool> {
    let Some(own) = held(state_dir)? else {
        return Ok(false);
    };
    let document = match take_key_statement(&own, statement, now) {
        Ok(document) => document,
        // The same one again, or one kept back.
        Err(KeyStatementError::NotNewer) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let copied = matches!(
        read(state_dir, CONTROLLER_KEYS_COPY_FILE),
        Ok(Some(copy)) if same_keys(&copy, &own)
    );
    if copied && same_keys(&own, &document) {
        return Ok(false);
    }
    store(state_dir, &document)?;
    let keys = |document: &str| {
        let mut thumbprints = thumbprints(document);
        thumbprints.sort();
        thumbprints
    };
    Ok(keys(&own) != keys(&document))
}

/// Take the keys a controller offered at a renewal, where this edge has none
/// and never had any.
pub fn take(state_dir: &Path, offered: Option<&str>) -> Result<Offered> {
    let Some(offered) = offered else {
        return Ok(Offered::Nothing);
    };
    if let Some(own) = held(state_dir)? {
        return Ok(if same_keys(&own, offered) {
            Offered::Known
        } else {
            Offered::Refused
        });
    }
    pin(state_dir, offered)?;
    Ok(Offered::Pinned)
}

/// [`take_statement`] and [`take`] at a renewal, saying in the log what came
/// of them. A renewal never fails over the keys: the token is what keeps the
/// edge connected.
pub fn take_at_renewal(state_dir: &Path, offered: &Offer) {
    let now = chrono::Utc::now().timestamp();
    if let Some(statement) = offered.statement.as_deref() {
        match take_statement(state_dir, statement, now) {
            Ok(true) => tracing::info!(
                thumbprints = ?held(state_dir)
                    .ok()
                    .flatten()
                    .as_deref()
                    .map(thumbprints)
                    .unwrap_or_default(),
                "the controller changed its command keys, stated by a key this edge holds"
            ),
            Ok(false) => {}
            Err(e) => tracing::warn!(
                error = format!("{e:#}"),
                "the controller's key statement was not taken; this edge's keys stay as they are"
            ),
        }
    }
    let offered = offered.to_pin(now);
    let offered = offered.as_deref();
    match take(state_dir, offered) {
        Ok(Offered::Pinned) => tracing::info!(
            thumbprints = ?offered.map(thumbprints).unwrap_or_default(),
            "the controller's command keys are pinned; compare the thumbprints with the \
             controller's own, on this host"
        ),
        Ok(Offered::Refused) => tracing::warn!(
            "the controller offered other command keys than this edge pinned; the pinned ones stay"
        ),
        Ok(Offered::Known | Offered::Nothing) => {}
        Err(e) => tracing::warn!(
            error = format!("{e:#}"),
            "the controller's command keys were not pinned"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aegis_orchestrator_core::infrastructure::edge::command_seal::{
        EdgeCommandSigner, CONTROLLER_KEYS_METADATA, CONTROLLER_KEY_STATEMENT_METADATA,
    };
    use aegis_orchestrator_core::infrastructure::seal::key_statement::KEY_STATEMENT_TYP;
    use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;

    fn keys(kid: &str) -> String {
        format!(
            r#"{{"iss":"https://c.example","keys":[{{"kty":"RSA","use":"sig","alg":"RS256","kid":"{kid}","n":"AQAB","e":"AQAB"}}]}}"#
        )
    }

    #[test]
    fn an_edge_without_keys_pins_the_ones_it_is_offered() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            take(dir.path(), Some(&keys("one"))).unwrap(),
            Offered::Pinned
        );
        assert_eq!(held(dir.path()).unwrap(), Some(keys("one")));
    }

    #[test]
    fn pinned_keys_are_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(CONTROLLER_KEYS_FILE);
        std::fs::write(&file, keys("one")).unwrap();
        assert_eq!(
            take(dir.path(), Some(&keys("two"))).unwrap(),
            Offered::Refused
        );
        assert_eq!(
            take(dir.path(), Some(&keys("one"))).unwrap(),
            Offered::Known
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), keys("one"));
    }

    /// A thumbprint is computed from the key: another `kid` does not change it.
    #[test]
    fn a_thumbprint_does_not_depend_on_the_kid() {
        let one = thumbprints(&keys("one"));
        assert_eq!(one.len(), 1);
        assert_eq!(one, thumbprints(&keys("two")));
        assert!(thumbprints("{").is_empty());
    }

    /// The copy's file name: a release that renamed it would lose the copy.
    const COPY: &str = "controller.jwks.held";

    /// A state directory with these two files.
    fn state(keys: Option<&str>, copy: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [(CONTROLLER_KEYS_FILE, keys), (COPY, copy)] {
            if let Some(text) = text {
                std::fs::write(dir.path().join(name), text).unwrap();
            }
        }
        dir
    }

    fn read(dir: &tempfile::TempDir, name: &str) -> Option<String> {
        std::fs::read_to_string(dir.path().join(name)).ok()
    }

    /// zaru ITEM-1864: a first pin keeps the keys twice.
    #[test]
    fn a_first_pin_keeps_a_copy_of_the_keys() {
        let dir = state(None, None);
        assert_eq!(
            take(dir.path(), Some(&keys("one"))).unwrap(),
            Offered::Pinned
        );
        assert_eq!(read(&dir, CONTROLLER_KEYS_FILE), Some(keys("one")));
        assert_eq!(read(&dir, COPY), Some(keys("one")));
    }

    /// Keys pinned before there was a copy get one.
    #[test]
    fn keys_without_a_copy_are_copied() {
        let dir = state(Some(&keys("one")), None);
        assert_eq!(
            take(dir.path(), Some(&keys("one"))).unwrap(),
            Offered::Known
        );
        assert_eq!(read(&dir, COPY), Some(keys("one")));
    }

    /// A keys file that is missing or empty comes back from the copy, and the
    /// edge keeps the time of it. What a controller offers is not used.
    #[test]
    fn lost_keys_come_back_from_the_copy_and_not_from_an_offer() {
        for lost in [None, Some(""), Some("\n")] {
            let dir = state(lost, Some(&keys("one")));
            assert_eq!(
                take(dir.path(), Some(&keys("two"))).unwrap(),
                Offered::Refused,
                "{lost:?}"
            );
            assert_eq!(read(&dir, CONTROLLER_KEYS_FILE), Some(keys("one")));
            assert_eq!(read(&dir, COPY), Some(keys("one")));
            assert!(read(&dir, "controller.jwks.restored").is_some(), "{lost:?}");
        }
    }

    /// Any trace of earlier keys means an offer is not used, also when the
    /// edge can no longer use the keys it had.
    #[test]
    fn an_offer_does_not_replace_keys_that_cannot_be_used() {
        let one = keys("one");
        for (own, copy) in [
            (Some(""), None),
            (Some("{"), None),
            (Some("{"), Some(one.as_str())),
            (None, Some("")),
            (None, Some("held\n")),
            (Some(""), Some("{")),
        ] {
            let dir = state(own, copy);
            assert!(
                take(dir.path(), Some(&one)).is_err(),
                "{own:?} and the copy {copy:?}"
            );
            assert_eq!(read(&dir, CONTROLLER_KEYS_FILE).as_deref(), own);
            assert_eq!(read(&dir, COPY).as_deref(), copy);
        }
    }

    #[test]
    fn what_is_no_keys_document_is_not_pinned() {
        let dir = tempfile::tempdir().unwrap();
        for offered in [
            "",
            "<html>",
            r#"{"iss":"https://c.example","keys":[]}"#,
            r#"{"keys":[]}"#,
        ] {
            assert!(take(dir.path(), Some(offered)).is_err(), "{offered}");
        }
        assert_eq!(take(dir.path(), None).unwrap(), Offered::Nothing);
        assert_eq!(held(dir.path()).unwrap(), None);
    }

    /// A controller key made for these tests, by its number.
    fn pem(n: usize) -> &'static str {
        static PEMS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
        let pems = PEMS.get_or_init(|| {
            use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
            (0..3)
                .map(|_| {
                    rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048)
                        .unwrap()
                        .to_pkcs1_pem(LineEnding::LF)
                        .unwrap()
                        .to_string()
                })
                .collect()
        });
        &pems[n]
    }

    /// Core signing with the key `current`, beside `next` or `previous`.
    fn core(current: usize, next: Option<usize>, previous: Option<usize>) -> SecurityTokenIssuer {
        SecurityTokenIssuer::new(pem(current), "https://c.example", &Default::default())
            .unwrap()
            .with_key_beside(next.map(pem), previous.map(pem))
            .unwrap()
    }

    /// What `core` offers at `now`, through the metadata of its answer.
    fn offer(core: SecurityTokenIssuer, now: i64) -> Offer {
        let signer = EdgeCommandSigner::new(std::sync::Arc::new(core));
        let mut metadata = tonic::metadata::MetadataMap::new();
        for (name, value) in [
            (CONTROLLER_KEYS_METADATA, signer.pinned_keys_metadata()),
            (
                CONTROLLER_KEY_STATEMENT_METADATA,
                futures::executor::block_on(signer.key_statement(now)).unwrap(),
            ),
        ] {
            metadata.insert(name, value.parse().unwrap());
        }
        Offer::from_metadata(&metadata)
    }

    fn statement(core: SecurityTokenIssuer, now: i64) -> String {
        offer(core, now).statement.unwrap()
    }

    /// A state directory of an edge enrolled at `core` at `now`.
    fn enrolled(core: SecurityTokenIssuer, now: i64) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        pin(dir.path(), &offer(core, now).to_pin(now).unwrap()).unwrap();
        dir
    }

    fn holds(dir: &tempfile::TempDir) -> Vec<String> {
        thumbprints(&held(dir.path()).unwrap().unwrap())
    }

    const NOW: i64 = 1_800_000_000;

    /// zaru ITEM-2138: a key change, from the announcement to the end.
    #[test]
    fn an_edge_follows_a_key_change_its_pinned_key_states() {
        let (old, new) = (
            core(0, None, None).kid().to_string(),
            core(1, None, None).kid().to_string(),
        );
        let dir = enrolled(core(0, None, None), NOW);
        assert_eq!(holds(&dir), [old.as_str()]);

        let announced = statement(core(0, Some(1), None), NOW + 10);
        assert!(take_statement(dir.path(), &announced, NOW + 10).unwrap());
        assert_eq!(holds(&dir), [old.as_str(), new.as_str()]);
        // The same keys, stated again after the switch.
        let switched = statement(core(1, None, Some(0)), NOW + 20);
        assert!(!take_statement(dir.path(), &switched, NOW + 20).unwrap());
        // What the controller offers beside it is what the edge has.
        let keys = offer(core(1, None, Some(0)), NOW + 20).keys;
        assert_eq!(take(dir.path(), keys.as_deref()).unwrap(), Offered::Known);

        let ended = statement(core(1, None, None), NOW + 30);
        assert!(take_statement(dir.path(), &ended, NOW + 30).unwrap());
        assert_eq!(holds(&dir), [new.as_str()]);
        assert_eq!(read(&dir, COPY), read(&dir, CONTROLLER_KEYS_FILE));
    }

    /// A statement kept back is refused, also by keys that came from the copy.
    #[test]
    fn restored_keys_take_no_older_statement() {
        let dir = enrolled(core(0, None, Some(1)), NOW);
        let kept_back = statement(core(0, Some(2), None), NOW + 10);
        let last = statement(core(0, None, None), NOW + 20);
        assert!(take_statement(dir.path(), &last, NOW + 20).unwrap());
        let document = read(&dir, COPY);

        std::fs::remove_file(dir.path().join(CONTROLLER_KEYS_FILE)).unwrap();
        assert!(!take_statement(dir.path(), &kept_back, NOW + 30).unwrap());
        assert_eq!(read(&dir, CONTROLLER_KEYS_FILE), document);
    }

    /// An edge that enrols during a change starts from the time of that
    /// change: a statement from before it does not take the new key away.
    #[test]
    fn an_edge_enrolled_during_a_change_takes_no_statement_from_before_it() {
        let before = statement(core(0, None, None), NOW - 10);
        let dir = enrolled(core(0, Some(1), None), NOW);
        assert!(!take_statement(dir.path(), &before, NOW + 10).unwrap());
        assert_eq!(holds(&dir).len(), 2);
    }

    /// The same for an edge that takes its first keys at a renewal.
    #[test]
    fn first_keys_taken_during_a_change_take_no_statement_from_before_it() {
        let now = chrono::Utc::now().timestamp();
        let before = statement(core(0, None, None), now - 10);
        let dir = state(None, None);
        take_at_renewal(dir.path(), &offer(core(0, Some(1), None), now));
        assert_eq!(holds(&dir).len(), 2);
        assert!(!take_statement(dir.path(), &before, now).unwrap());
        assert_eq!(holds(&dir).len(), 2);
    }

    /// Nearly every renewal brings a newer statement. One that names the keys
    /// the edge has writes neither file: the time in the document would show it.
    #[test]
    fn a_statement_of_the_same_keys_writes_nothing() {
        let dir = enrolled(core(0, Some(1), None), NOW);
        let document = read(&dir, CONTROLLER_KEYS_FILE);
        let again = statement(core(0, Some(1), None), NOW + 1200);
        assert!(!take_statement(dir.path(), &again, NOW + 1200).unwrap());
        assert_eq!(read(&dir, CONTROLLER_KEYS_FILE), document);
        assert_eq!(read(&dir, COPY), document);
    }

    /// A stop between the two writes leaves the copy with other keys. The next
    /// statement brings the files together, whichever keys it names.
    #[test]
    fn a_copy_with_other_keys_is_brought_up_to_date() {
        let dir = enrolled(core(0, None, None), NOW);
        let other = offer(core(0, Some(1), None), NOW + 10)
            .to_pin(NOW + 10)
            .unwrap();
        std::fs::write(dir.path().join(COPY), other).unwrap();
        let same = statement(core(0, None, None), NOW + 20);
        assert!(!take_statement(dir.path(), &same, NOW + 20).unwrap());
        assert_eq!(holds(&dir).len(), 1);
        assert_eq!(read(&dir, COPY), read(&dir, CONTROLLER_KEYS_FILE));
    }

    /// The keys file is touched only once the copy is written.
    #[test]
    fn a_copy_that_cannot_be_written_leaves_the_keys_file_alone() {
        let dir = enrolled(core(0, None, None), NOW);
        let document = read(&dir, CONTROLLER_KEYS_FILE);
        std::fs::remove_file(dir.path().join(COPY)).unwrap();
        std::fs::create_dir_all(dir.path().join(COPY).join("in the way")).unwrap();
        let announced = statement(core(0, Some(1), None), NOW + 10);
        assert!(take_statement(dir.path(), &announced, NOW + 10).is_err());
        assert_eq!(read(&dir, CONTROLLER_KEYS_FILE), document);
    }

    /// An empty or damaged copy is written again from a good keys file.
    #[test]
    fn a_broken_copy_is_replaced_from_the_keys_file() {
        for broken in ["", "\n", "{", "held\n"] {
            let dir = state(Some(&keys("one")), Some(broken));
            assert_eq!(held(dir.path()).unwrap(), Some(keys("one")));
            assert_eq!(read(&dir, COPY), Some(keys("one")), "{broken:?}");
        }
    }

    /// Whatever is no statement of a key the edge holds changes nothing, and
    /// an edge that has no keys, or cannot use them, takes none from one.
    #[test]
    fn a_refused_statement_leaves_the_keys_as_they_are() {
        let stranger = statement(core(2, None, None), NOW + 10);
        let good = statement(core(0, Some(1), None), NOW + 10);
        let endless = serde_json::json!({
            "iss": "https://c.example",
            "keys": core(0, Some(1), None).jwks()["keys"],
            "iat": NOW + 10,
        });
        let signer = core(0, None, None);
        let endless =
            futures::executor::block_on(signer.sign_typed(KEY_STATEMENT_TYP, &endless)).unwrap();
        let dir = enrolled(core(0, None, None), NOW);
        let document = read(&dir, CONTROLLER_KEYS_FILE);
        for refused in [stranger.as_str(), endless.as_str(), "", "a.b.c"] {
            assert!(take_statement(dir.path(), refused, NOW + 10).is_err());
            assert_eq!(read(&dir, CONTROLLER_KEYS_FILE), document);
            assert_eq!(read(&dir, COPY), document);
        }

        let never = state(None, None);
        assert!(!take_statement(never.path(), &good, NOW + 10).unwrap());
        assert_eq!(held(never.path()).unwrap(), None);
        let damaged = state(Some("{"), document.as_deref());
        assert!(take_statement(damaged.path(), &good, NOW + 10).is_err());
        assert_eq!(read(&damaged, CONTROLLER_KEYS_FILE).as_deref(), Some("{"));
    }

    /// A controller of an earlier release sends no statement.
    #[test]
    fn keys_without_a_statement_are_pinned_as_they_came() {
        let offer = Offer {
            keys: Some(keys("one")),
            statement: None,
        };
        assert_eq!(offer.to_pin(NOW), Some(keys("one")));
        assert_eq!(Offer::default().to_pin(NOW), None);
    }
}
