// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: MIT
//! The shared vectors, `test-vectors/service-envelope.json`: every valid
//! envelope is accepted and re-signed byte for byte, and every refused one
//! fails exactly the check it names (the matrix: each of the seven checks
//! failing alone). The TypeScript port runs the same file.

use std::collections::HashSet;
use std::sync::Arc;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use ed25519_dalek::SigningKey;
use seal_protocol::{
    Check, JwksCache, MemoryReplayStore, Request, RoleTable, ServiceEnvelope, SignedRequest,
    Verifier, VerifierConfig,
};
use serde_json::Value;

fn vectors() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../test-vectors/service-envelope.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("the vectors")).expect("JSON")
}

fn verifier(v: &Value) -> Verifier {
    let mut roles = RoleTable::new();
    for (role, prefixes) in v["role_table"]["routes"].as_object().unwrap() {
        for prefix in prefixes.as_array().unwrap() {
            roles = roles.allow(role, prefix.as_str().unwrap());
        }
    }
    for role in v["role_table"]["act_roles"].as_array().unwrap() {
        roles = roles.allow_act(role.as_str().unwrap());
    }
    let jwks = serde_json::to_vec(&v["jwks"]).unwrap();
    Verifier::new(
        VerifierConfig {
            issuer: v["issuer"].as_str().unwrap().into(),
            receiver: v["receiver"].as_str().unwrap().into(),
            roles,
        },
        Arc::new(JwksCache::from_document(&jwks, 0).unwrap()),
        Arc::new(MemoryReplayStore::default()),
    )
}

struct Req {
    method: String,
    path: String,
    body: Vec<u8>,
    tenant: Option<String>,
    execution: Option<String>,
}

impl Req {
    fn of(r: &Value) -> Self {
        Self {
            method: r["method"].as_str().unwrap().into(),
            path: r["path_or_rpc"].as_str().unwrap().into(),
            body: STANDARD.decode(r["body_base64"].as_str().unwrap()).unwrap(),
            tenant: r["tenant_id"].as_str().map(str::to_string),
            execution: r["execution_id"].as_str().map(str::to_string),
        }
    }

    fn request(&self) -> Request<'_> {
        Request {
            method: &self.method,
            path_or_rpc: &self.path,
            body: &self.body,
            tenant_id: self.tenant.as_deref(),
            execution_id: self.execution.as_deref(),
        }
    }
}

fn envelope(e: &Value) -> ServiceEnvelope {
    ServiceEnvelope::from_json(&serde_json::to_vec(e).unwrap()).expect("an envelope")
}

fn signing_key(v: &Value, name: &str) -> SigningKey {
    let seed = URL_SAFE_NO_PAD
        .decode(v["keys"][name]["seed_base64url"].as_str().unwrap())
        .unwrap();
    SigningKey::from_bytes(&seed.try_into().unwrap())
}

#[test]
fn every_valid_envelope_is_accepted_and_its_canonical_message_is_the_vectors() {
    let v = vectors();
    let now = v["now"].as_i64().unwrap();
    for case in v["valid"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let e = envelope(&case["envelope"]);
        assert_eq!(
            String::from_utf8(e.canonical_message().unwrap()).unwrap(),
            case["canonical"].as_str().unwrap(),
            "{name}: canonical message"
        );
        let req = Req::of(&case["request"]);
        let caller = verifier(&v)
            .verify(&e, &req.request(), now)
            .unwrap_or_else(|r| panic!("{name}: {r}"));
        assert_eq!(
            caller.claims.sub,
            case["caller"]["sub"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            caller.claims.role,
            case["caller"]["role"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(
            caller.act.map(|a| a.exec_id),
            case["caller"]["act_exec_id"].as_str().map(str::to_string),
            "{name}"
        );
        // The wire forms round-trip.
        assert_eq!(ServiceEnvelope::from_json(&e.to_json()).unwrap(), e);
        assert_eq!(ServiceEnvelope::from_header(&e.to_header()).unwrap(), e);
    }
}

#[test]
fn signing_the_vectors_request_reproduces_its_envelope() {
    let v = vectors();
    for case in v["valid"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let expected = envelope(&case["envelope"]);
        let key_name = v["keys"]
            .as_object()
            .unwrap()
            .iter()
            .find(|(_, k)| k["public_key"] == case["envelope"]["public_key"])
            .map(|(n, _)| n.clone())
            .unwrap();
        let req = Req::of(&case["request"]);
        let signed = ServiceEnvelope::sign(
            &signing_key(&v, &key_name),
            SignedRequest {
                security_token: &expected.security_token,
                act_token: expected.act_token.as_deref(),
                method: &req.method,
                path_or_rpc: &req.path,
                body: &req.body,
            },
            expected.timestamp,
        )
        .unwrap();
        assert_eq!(signed, expected, "{name}");
    }
}

/// The matrix: one verifier per case, each case failing exactly the check
/// it names, and every one of the seven checks covered.
#[test]
fn every_refused_envelope_fails_exactly_its_check() {
    let v = vectors();
    let now = v["now"].as_i64().unwrap();
    let mut covered = HashSet::new();
    for case in v["refused"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let expected = Check::from_name(case["check"].as_str().unwrap()).unwrap();
        let e = envelope(&case["envelope"]);
        let req = Req::of(&case["request"]);
        let verifier = verifier(&v);
        if case["repeat"].as_bool() == Some(true) {
            verifier
                .verify(&e, &req.request(), now)
                .unwrap_or_else(|r| panic!("{name}: the first use is refused: {r}"));
        }
        let refusal = verifier
            .verify(&e, &req.request(), now)
            .expect_err(&format!("{name}: accepted"));
        assert_eq!(refusal.check, expected, "{name}: {refusal}");
        covered.insert(expected);
    }
    assert_eq!(
        covered.len(),
        7,
        "the matrix does not cover every check: {covered:?}"
    );
}

#[test]
fn a_proof_of_possession_is_taken_on_the_attestation_route_alone() {
    let v = vectors();
    let now = v["now"].as_i64().unwrap();
    let p = &v["possession"];
    let req = Req::of(&p["valid"]["request"]);
    let key = verifier(&v)
        .verify_possession(&envelope(&p["valid"]["envelope"]), &req.request(), now)
        .expect("the proof");
    assert_eq!(
        URL_SAFE_NO_PAD.encode(key),
        p["valid"]["public_key"].as_str().unwrap()
    );
    // The same envelope is no service envelope anywhere.
    let refusal = verifier(&v)
        .verify(&envelope(&p["valid"]["envelope"]), &req.request(), now)
        .expect_err("an empty token through verify");
    assert_eq!(refusal.check, Check::TokenSignature);
    for case in p["refused"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let req = Req::of(&case["request"]);
        let refusal = verifier(&v)
            .verify_possession(&envelope(&case["envelope"]), &req.request(), now)
            .expect_err(&format!("{name}: accepted"));
        assert_eq!(
            refusal.check,
            Check::from_name(case["check"].as_str().unwrap()).unwrap(),
            "{name}: {refusal}"
        );
    }
}

/// aegis-architecture ITEM-47: an envelope is remembered for as long as
/// freshness still admits it. First seen when the receiver's clock is
/// `MAX_SKEW_SECONDS` behind its timestamp, it is still fresh
/// `MAX_SKEW_SECONDS` after its timestamp; a copy replayed at that edge is
/// refused at check 4 as already used, not admitted a second time.
#[test]
fn an_envelope_replayed_at_the_far_edge_of_its_window_is_refused() {
    let v = vectors();
    let case = &v["valid"][0];
    let e = envelope(&case["envelope"]);
    let req = Req::of(&case["request"]);
    let skew = seal_protocol::MAX_SKEW_SECONDS;
    let verifier = verifier(&v);
    verifier
        .verify(&e, &req.request(), e.timestamp - skew)
        .unwrap_or_else(|r| panic!("the first use is refused: {r}"));
    let refusal = verifier
        .verify(&e, &req.request(), e.timestamp + skew)
        .expect_err("the replay at the far edge of the window was admitted");
    assert_eq!(refusal.check, Check::Freshness, "{refusal}");
    assert_eq!(refusal.reason, "the envelope was already used", "{refusal}");
}
