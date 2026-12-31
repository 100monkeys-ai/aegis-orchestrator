// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The orchestrator's SEAL verifier remembers an envelope for as long as
//! freshness admits it (aegis-architecture ITEM-294). The verifier is the
//! vendored seal-protocol crate's, run here over the shared vectors it was
//! vendored with.

use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use seal_protocol::{
    Check, JwksCache, MemoryReplayStore, Request, RoleTable, ServiceEnvelope, Verifier,
    VerifierConfig, MAX_SKEW_SECONDS,
};
use serde_json::Value;

const VECTORS: &str =
    include_str!("../../../vendor/seal-protocol/test-vectors/service-envelope.json");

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

/// First seen when the receiver's clock is `MAX_SKEW_SECONDS` behind the
/// envelope's timestamp, the envelope is still fresh `MAX_SKEW_SECONDS` after
/// it; there a second use is refused as already used.
#[test]
fn an_envelope_is_remembered_to_the_far_edge_of_its_window() {
    let v: Value = serde_json::from_str(VECTORS).unwrap();
    let case = &v["valid"][0];
    let envelope = ServiceEnvelope::from_json(&serde_json::to_vec(&case["envelope"]).unwrap())
        .expect("an envelope");
    let r = &case["request"];
    let body = STANDARD.decode(r["body_base64"].as_str().unwrap()).unwrap();
    let request = Request {
        method: r["method"].as_str().unwrap(),
        path_or_rpc: r["path_or_rpc"].as_str().unwrap(),
        body: &body,
        tenant_id: r["tenant_id"].as_str(),
        execution_id: r["execution_id"].as_str(),
    };
    let verifier = verifier(&v);
    verifier
        .verify(&envelope, &request, envelope.timestamp - MAX_SKEW_SECONDS)
        .unwrap_or_else(|refusal| panic!("the first use is refused: {refusal}"));
    let refusal = verifier
        .verify(&envelope, &request, envelope.timestamp + MAX_SKEW_SECONDS)
        .expect_err("the second use was admitted");
    assert_eq!(refusal.check, Check::Freshness, "{refusal}");
    assert_eq!(refusal.reason, "the envelope was already used", "{refusal}");
}
