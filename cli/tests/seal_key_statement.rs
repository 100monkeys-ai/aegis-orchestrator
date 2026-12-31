// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How the controller's command key is changed (zaru ITEM-2138): the key an
//! edge has pinned signs a statement naming the keys the edge holds from then
//! on. These tests need several RSA keys, which this crate can make.

use std::sync::{Arc, OnceLock};

use aegis_orchestrator_core::domain::node_config::SealConfig;
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
    InvokeToolCommand, SealEnvelope,
};
use aegis_orchestrator_core::infrastructure::edge::command_seal::{
    verify_command, EdgeCommandSigner, EDGE_COMMAND_TYP,
};
use aegis_orchestrator_core::infrastructure::seal::key_statement::{
    take_key_statement, KeyStatementClaims, KeyStatementError, KEY_STATEMENT_EXPIRY_LEEWAY_SECONDS,
    KEY_STATEMENT_LIFETIME_SECONDS, KEY_STATEMENT_MEMBER, KEY_STATEMENT_TYP,
};
use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;
use futures::executor::block_on;
use serde_json::{json, Value};

const ISSUER: &str = "https://api.example.test";
const EDGE: &str = "n-1";
const NOW: i64 = 1_800_000_000;

struct Pems {
    old: String,
    new: String,
    stranger: String,
}

fn pems() -> &'static Pems {
    static PEMS: OnceLock<Pems> = OnceLock::new();
    PEMS.get_or_init(|| {
        use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
        let make = || {
            rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048)
                .unwrap()
                .to_pkcs1_pem(LineEnding::LF)
                .unwrap()
                .to_string()
        };
        Pems {
            old: make(),
            new: make(),
            stranger: make(),
        }
    })
}

fn issuer(pem: &str) -> SecurityTokenIssuer {
    SecurityTokenIssuer::new(pem, ISSUER, &SealConfig::default()).unwrap()
}

/// Core with the old key alone, as before a change.
fn before() -> SecurityTokenIssuer {
    issuer(&pems().old)
}

/// Core announcing the new key: the old one still signs.
fn announcing() -> SecurityTokenIssuer {
    before().with_key_beside(Some(&pems().new), None).unwrap()
}

/// Core signing with the new key, the old one still at hand.
fn switched() -> SecurityTokenIssuer {
    issuer(&pems().new)
        .with_key_beside(None, Some(&pems().old))
        .unwrap()
}

/// Core with the new key alone, as at the end of a change.
fn after() -> SecurityTokenIssuer {
    issuer(&pems().new)
}

fn statement(core: &SecurityTokenIssuer, now: i64) -> String {
    block_on(core.published_jwks(now)).unwrap()[KEY_STATEMENT_MEMBER]
        .as_str()
        .unwrap()
        .to_string()
}

fn signed_by(core: &SecurityTokenIssuer, typ: &str, claims: &KeyStatementClaims) -> String {
    block_on(core.sign_typed(typ, claims)).unwrap()
}

/// What an edge pins when it enrols at `core`.
fn enrolled_at(core: SecurityTokenIssuer) -> String {
    EdgeCommandSigner::new(Arc::new(core)).pinned_keys_document()
}

fn kids(document: &str) -> Vec<String> {
    let document: Value = serde_json::from_str(document).unwrap();
    document["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key["kid"].as_str().unwrap().to_string())
        .collect()
}

fn sealed_by(core: SecurityTokenIssuer) -> InvokeToolCommand {
    let mut command = InvokeToolCommand {
        command_id: "c-1".into(),
        security_context_name: "host-admin".into(),
        seal_envelope: Some(SealEnvelope::default()),
        tool_name: "host.facts".into(),
        args: None,
        deadline: None,
    };
    let signer = EdgeCommandSigner::new(Arc::new(core));
    block_on(signer.seal(&mut command, EDGE)).unwrap();
    command
}

fn runs(document: &str, command: &InvokeToolCommand) -> bool {
    verify_command(Some(document), EDGE, command).is_ok()
}

#[test]
fn one_key_alone_is_published_and_pinned_as_it_always_was() {
    let core = before();
    let keys = core.jwks();
    assert_eq!(keys.as_object().unwrap().len(), 1);
    assert_eq!(keys["keys"].as_array().unwrap().len(), 1);

    let mut published = block_on(core.published_jwks(NOW)).unwrap();
    assert!(published
        .as_object_mut()
        .unwrap()
        .remove(KEY_STATEMENT_MEMBER)
        .is_some());
    assert_eq!(published.to_string(), keys.to_string());

    let mut pinned = keys;
    pinned["iss"] = json!(ISSUER);
    assert_eq!(enrolled_at(before()), pinned.to_string());
}

/// A reader that knows only `keys` reads the published document as before.
#[test]
fn a_reader_of_the_keys_ignores_the_statement() {
    let published = block_on(announcing().published_jwks(NOW)).unwrap();
    let set: jsonwebtoken::jwk::JwkSet = serde_json::from_value(published).unwrap();
    assert!(set.find(before().kid()).is_some());
    assert!(set.find(after().kid()).is_some());
}

#[test]
fn an_edge_takes_the_new_key_and_runs_what_either_key_seals() {
    let pinned = enrolled_at(before());
    let (by_old, by_new) = (sealed_by(announcing()), sealed_by(switched()));
    assert!(runs(&pinned, &by_old));
    assert!(!runs(&pinned, &by_new));

    let taken = take_key_statement(&pinned, &statement(&announcing(), NOW), NOW).unwrap();
    assert_eq!(kids(&taken), [before().kid(), after().kid()]);
    assert!(runs(&taken, &by_old));
    assert!(runs(&taken, &by_new));
}

/// An edge that was away during the announcement still holds the old key
/// alone; the old key signs the statement after the switch too.
#[test]
fn an_edge_that_was_away_takes_the_new_key_after_the_switch() {
    let pinned = enrolled_at(before());
    let taken = take_key_statement(&pinned, &statement(&switched(), NOW), NOW).unwrap();
    assert!(runs(&taken, &sealed_by(switched())));
}

#[test]
fn an_edge_drops_the_old_key_at_the_end() {
    let both = enrolled_at(switched());
    assert_eq!(kids(&both).len(), 2);
    let taken = take_key_statement(&both, &statement(&after(), NOW), NOW).unwrap();
    assert_eq!(kids(&taken), [after().kid()]);
    assert!(runs(&taken, &sealed_by(after())));
    assert!(!runs(&taken, &sealed_by(before())));
}

/// The document an edge keeps carries the issue time of the statement it
/// took, so whatever is restored from it refuses an older one as well.
#[test]
fn a_statement_no_newer_than_the_last_one_taken_is_refused() {
    let both = enrolled_at(switched());
    let earlier = statement(&switched(), NOW);
    let taken = take_key_statement(&both, &statement(&after(), NOW + 100), NOW + 100).unwrap();
    let kept: Value = serde_json::from_str(&taken).unwrap();
    assert_eq!(kept["statement_iat"], NOW + 100);

    // Signed by a key it holds, and older.
    let own = |iat: i64| {
        let claims = claims(&announcing(), iat);
        signed_by(&after(), KEY_STATEMENT_TYP, &claims)
    };
    for iat in [NOW, NOW + 100] {
        assert_eq!(
            take_key_statement(&taken, &own(iat), NOW + 200),
            Err(KeyStatementError::NotNewer)
        );
    }
    assert!(take_key_statement(&taken, &own(NOW + 101), NOW + 200).is_ok());
    // Signed by the key it has dropped.
    assert_eq!(
        take_key_statement(&taken, &earlier, NOW + 200),
        Err(KeyStatementError::UnknownSigner)
    );
}

fn claims(core: &SecurityTokenIssuer, iat: i64) -> KeyStatementClaims {
    KeyStatementClaims {
        iss: ISSUER.into(),
        keys: core.jwks()["keys"].as_array().unwrap().clone(),
        iat,
        exp: iat + KEY_STATEMENT_LIFETIME_SECONDS,
    }
}

#[test]
fn only_a_key_the_edge_holds_can_state_its_keys() {
    let pinned = enrolled_at(before());
    let good = claims(&announcing(), NOW);
    let take = |statement: &str| take_key_statement(&pinned, statement, NOW);
    let signed = |claims: &KeyStatementClaims| {
        take(&signed_by(&before(), KEY_STATEMENT_TYP, claims))
    };
    assert!(signed(&good).is_ok());

    let stranger = issuer(&pems().stranger);
    assert_eq!(
        take(&signed_by(&stranger, KEY_STATEMENT_TYP, &good)),
        Err(KeyStatementError::UnknownSigner)
    );
    // The new key cannot introduce itself.
    assert_eq!(
        take(&signed_by(&after(), KEY_STATEMENT_TYP, &good)),
        Err(KeyStatementError::UnknownSigner)
    );
    assert_eq!(
        take(&signed_by(&before(), EDGE_COMMAND_TYP, &good)),
        Err(KeyStatementError::NotAStatement)
    );
    assert_eq!(take("not a jws"), Err(KeyStatementError::NotAStatement));

    // A changed body under a good signature.
    let one = signed_by(&before(), KEY_STATEMENT_TYP, &good);
    let other = signed_by(&before(), KEY_STATEMENT_TYP, &claims(&stranger, NOW));
    let (one, other): (Vec<_>, Vec<_>) = (one.split('.').collect(), other.split('.').collect());
    assert!(matches!(
        take(&[one[0], other[1], one[2]].join(".")),
        Err(KeyStatementError::Invalid(_))
    ));

    let mut elsewhere = good.clone();
    elsewhere.iss = "https://other.example.test".into();
    assert!(matches!(
        signed(&elsewhere),
        Err(KeyStatementError::Invalid(_))
    ));
}

#[test]
fn a_statement_names_at_least_one_key_and_each_by_its_thumbprint() {
    let pinned = enrolled_at(before());
    let signed = |keys: Vec<Value>| {
        let mut claims = claims(&before(), NOW);
        claims.keys = keys;
        let statement = signed_by(&before(), KEY_STATEMENT_TYP, &claims);
        take_key_statement(&pinned, &statement, NOW)
    };
    let mut renamed = after().jwks()["keys"][0].clone();
    renamed["kid"] = json!(before().kid());
    let mut unnamed = after().jwks()["keys"][0].clone();
    unnamed.as_object_mut().unwrap().remove("kid");
    let symmetric = json!({ "kty": "oct", "k": "AAAA", "kid": "k", "use": "sig" });
    for keys in [
        vec![],
        vec![renamed],
        vec![unnamed],
        vec![symmetric],
        vec![json!("key")],
    ] {
        assert!(
            matches!(signed(keys.clone()), Err(KeyStatementError::BadKeys(_))),
            "{keys:?}"
        );
    }
}

/// The clocks of core and an edge may differ: by a minute for the expiry, as
/// for a command's seal, and by a statement's whole life for its issue time.
#[test]
fn a_statement_is_refused_once_it_has_expired_or_from_far_ahead() {
    let pinned = enrolled_at(before());
    let statement = statement(&announcing(), NOW);
    let at = |now: i64| take_key_statement(&pinned, &statement, now);

    let end = NOW + KEY_STATEMENT_LIFETIME_SECONDS + KEY_STATEMENT_EXPIRY_LEEWAY_SECONDS;
    assert!(at(end).is_ok());
    assert_eq!(at(end + 1), Err(KeyStatementError::Expired));
    assert!(at(NOW - KEY_STATEMENT_LIFETIME_SECONDS).is_ok());
    assert_eq!(
        at(NOW - KEY_STATEMENT_LIFETIME_SECONDS - 1),
        Err(KeyStatementError::FromTheFuture)
    );
}

#[test]
fn damaged_pinned_keys_take_no_statement() {
    let statement = statement(&announcing(), NOW);
    for pinned in ["", "<html>", r#"{"keys":[]}"#] {
        assert!(
            matches!(
                take_key_statement(pinned, &statement, NOW),
                Err(KeyStatementError::BadPinnedKeys(_))
            ),
            "{pinned}"
        );
    }
}

/// The published document is read without a credential, so reading it often
/// does not sign often.
#[test]
fn a_statement_is_signed_again_after_a_minute() {
    let core = announcing();
    let first = statement(&core, NOW);
    assert_eq!(statement(&core, NOW + 59), first);
    assert_ne!(statement(&core, NOW + 60), first);
}

#[test]
fn core_refuses_two_keys_beside_its_own_and_its_own_twice() {
    let p = pems();
    assert!(before()
        .with_key_beside(Some(&p.new), Some(&p.stranger))
        .is_err());
    assert!(before().with_key_beside(Some(&p.old), None).is_err());
    assert!(before().with_key_beside(None, Some(&p.old)).is_err());
    assert!(before().with_key_beside(Some("no key"), None).is_err());

    let core = before().with_key_beside(None, None).unwrap();
    assert_eq!(core.jwks(), before().jwks());
}
