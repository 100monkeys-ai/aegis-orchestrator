// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The controller keys an edge pinned (zaru ITEM-1480, ITEM-1864).
//!
//! An edge pins them when it enrols. One that enrolled before they existed
//! takes them once, at a token renewal.
//!
//! The edge keeps the document twice: [`CONTROLLER_KEYS_FILE`], which it
//! checks seals with, and [`CONTROLLER_KEYS_COPY_FILE`]. A keys file that is
//! missing or empty is restored from the copy, on the host. Nothing a
//! controller offers replaces keys the edge has or had, because the relay an
//! edge enrolled at answers its renewals ([`held`] has the whole rule).

use anyhow::{Context, Result};
use std::path::Path;

use aegis_orchestrator_core::infrastructure::edge::command_seal::{
    check_keys_document, CONTROLLER_KEYS_FILE,
};

use super::grpc;

/// The file in an edge's state directory holding the second copy of its keys
/// document.
pub const CONTROLLER_KEYS_COPY_FILE: &str = "controller.jwks.held";

/// The file in an edge's state directory saying when its keys last came back
/// from the copy (RFC 3339). An enrolment removes it.
pub const CONTROLLER_KEYS_RESTORED_FILE: &str = "controller.jwks.restored";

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
/// | good | any | the keys file; a missing copy is written |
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
        if matches!(copy, Ok(None)) {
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

/// Pin `document` in `state_dir`: the copy first, then the keys file. Only an
/// enrolment, or the first pin of an edge that never had keys, may do this.
pub fn pin(state_dir: &Path, document: &str) -> Result<()> {
    check_keys_document(document)?;
    grpc::atomic_write_secret(
        &state_dir.join(CONTROLLER_KEYS_COPY_FILE),
        document.as_bytes(),
    )
    .context("copy the controller's keys")?;
    grpc::atomic_write_secret(&state_dir.join(CONTROLLER_KEYS_FILE), document.as_bytes())
        .context("pin the controller's keys")?;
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

/// Take the keys a controller offered at a renewal, where this edge has none
/// and never had any.
pub fn take(state_dir: &Path, offered: Option<&str>) -> Result<Offered> {
    let Some(offered) = offered else {
        return Ok(Offered::Nothing);
    };
    if let Some(own) = held(state_dir)? {
        let read = |d: &str| serde_json::from_str::<serde_json::Value>(d).ok();
        return Ok(if read(&own) == read(offered) {
            Offered::Known
        } else {
            Offered::Refused
        });
    }
    pin(state_dir, offered)?;
    Ok(Offered::Pinned)
}

/// [`take`] at a renewal, saying in the log what came of it. A renewal never
/// fails over the keys: the token is what keeps the edge connected.
pub fn take_at_renewal(state_dir: &Path, offered: Option<&str>) {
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
}
