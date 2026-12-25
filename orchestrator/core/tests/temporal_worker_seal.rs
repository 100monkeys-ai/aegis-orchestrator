// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The orchestrator signs its calls to the temporal worker's HTTP API (zaru
//! ITEM-1463; Jeshua Q-32, "These should be SEALed"; AEGIS ADR-167 D2 and
//! its Update of 2026-12-20). Each call carries a `Seal-Envelope` header
//! over the exact body bytes sent, with a service token of role
//! `orchestrator` for the audience `temporal-worker`. A stand-in worker
//! here verifies it with the shared seal-protocol verifier, as the worker's
//! middleware does (lane security/s03/item-1463-worker-seal), and refuses
//! an unsigned or altered call. With no signer the client sends nothing.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use aegis_orchestrator_core::application::ports::{
    WorkflowDefinitionRefused, WorkflowWorkerUnavailable,
};
use aegis_orchestrator_core::domain::node_config::SealConfig;
use aegis_orchestrator_core::infrastructure::seal::signature::SecurityTokenIssuer;
use aegis_orchestrator_core::infrastructure::seal::worker_calls::{
    WorkerCallSigner, WorkerCallSignerSlot, ORCHESTRATOR_ROLE, TEMPORAL_WORKER_AUDIENCE,
};
use aegis_orchestrator_core::infrastructure::temporal_client::{
    give_worker_definition, signed_worker_request,
};
use seal_protocol::{
    JwksCache, MemoryReplayStore, Request, RoleTable, ServiceEnvelope, Verifier, VerifierConfig,
    HTTP_HEADER,
};

const ISSUER: &str = "https://api.example.test";

/// A test key, made for these tests and used nowhere else.
const TEST_RSA_PRIVATE_PEM: &str = include_str!("fixtures/seal-test-rsa.pem");

fn issuer() -> Arc<SecurityTokenIssuer> {
    Arc::new(
        SecurityTokenIssuer::new(TEST_RSA_PRIVATE_PEM, ISSUER, &SealConfig::default()).unwrap(),
    )
}

/// One request as the stand-in worker read it.
#[derive(Debug, Clone)]
struct Received {
    method: String,
    path: String,
    envelope: Option<String>,
    body: Vec<u8>,
}

/// A stand-in for the worker on 127.0.0.1: it records each request and
/// answers 200 `{"status":"registered"}`.
fn worker() -> (String, Arc<Mutex<Vec<Received>>>) {
    worker_answering(&[])
}

/// As [`worker`], and its first requests are answered `statuses`, in order.
fn worker_answering(statuses: &[u16]) -> (String, Arc<Mutex<Vec<Received>>>) {
    let mut statuses = Vec::from(statuses).into_iter();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let head_end = loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break None;
                }
                raw.extend_from_slice(&chunk[..n]);
                if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(at + 4);
                }
            };
            let Some(head_end) = head_end else { continue };
            let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
            let mut lines = head.split("\r\n");
            let mut start = lines.next().unwrap_or("").split(' ');
            let method = start.next().unwrap_or("").to_string();
            let path = start.next().unwrap_or("").to_string();
            let mut length = 0usize;
            let mut envelope = None;
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    let value = value.trim().to_string();
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.parse().unwrap_or(0);
                    } else if name.eq_ignore_ascii_case(HTTP_HEADER) {
                        envelope = Some(value);
                    }
                }
            }
            let mut body = raw[head_end..].to_vec();
            while body.len() < length {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            record.lock().unwrap().push(Received {
                method,
                path,
                envelope,
                body,
            });
            let status = statuses.next().unwrap_or(200);
            let answer: &[u8] = if status == 200 {
                br#"{"status":"registered"}"#
            } else {
                br#"{"error":"the-worker's-own-words"}"#
            };
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 {status} Answer\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    answer.len()
                )
                .as_bytes(),
            );
            let _ = stream.write_all(answer);
        }
    });
    (base, seen)
}

/// The worker's verifier: the issuer's JWKS, the receiver `temporal-worker`,
/// and role `orchestrator` admitted on the worker's routes.
fn worker_verifier(issuer: &SecurityTokenIssuer) -> Verifier {
    let jwks = serde_json::to_vec(&issuer.jwks()).unwrap();
    let now = chrono::Utc::now().timestamp();
    Verifier::new(
        VerifierConfig {
            issuer: ISSUER.to_string(),
            receiver: TEMPORAL_WORKER_AUDIENCE.to_string(),
            roles: RoleTable::aegis()
                .allow(ORCHESTRATOR_ROLE, "/register-workflow")
                .allow(ORCHESTRATOR_ROLE, "/workflows"),
        },
        Arc::new(JwksCache::from_document(&jwks, now).unwrap()),
        Arc::new(MemoryReplayStore::default()),
    )
}

/// What the stand-in worker's middleware answers for `received`, verified
/// over `body`: the role it admitted, or the refusal.
fn admit(verifier: &Verifier, received: &Received, body: &[u8]) -> Result<String, String> {
    let header = received
        .envelope
        .as_deref()
        .ok_or_else(|| format!("401: no {HTTP_HEADER} header"))?;
    let envelope = ServiceEnvelope::from_header(header).map_err(|e| format!("401: {e}"))?;
    verifier
        .verify(
            &envelope,
            &Request {
                method: &received.method,
                path_or_rpc: &received.path,
                body,
                tenant_id: None,
                execution_id: None,
            },
            chrono::Utc::now().timestamp(),
        )
        .map(|caller| caller.claims.role)
        .map_err(|refusal| format!("401: {refusal}"))
}

#[tokio::test]
async fn a_registration_carries_an_orchestrator_envelope_the_worker_admits() {
    let issuer = issuer();
    let slot = WorkerCallSignerSlot::default();
    slot.set(WorkerCallSigner::new(issuer.clone()));
    let (base, seen) = worker();
    let http = reqwest::Client::new();
    let body = serde_json::to_vec(&serde_json::json!({ "workflow_id": "wf-1" })).unwrap();
    let url = format!("{base}/register-workflow");

    // Two identical registrations in the same second: each is its own
    // envelope, so neither is a replay of the other.
    for _ in 0..2 {
        let response = signed_worker_request(
            &http,
            &slot,
            reqwest::Method::POST,
            &url,
            Some(body.clone()),
        )
        .await
        .expect("a signed call is sent");
        assert!(response.status().is_success());
    }

    let verifier = worker_verifier(&issuer);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "two calls reached the worker");
    for received in &seen {
        assert_eq!(received.method, "POST");
        assert_eq!(received.path, "/register-workflow");
        assert_eq!(received.body, body, "the body is sent as signed");
        assert_eq!(
            admit(&verifier, received, &received.body),
            Ok(ORCHESTRATOR_ROLE.to_string()),
            "the worker admits the orchestrator's envelope"
        );
    }

    // The same envelope over another body is refused: the digest binds it.
    let mut altered = seen[0].clone();
    altered.envelope = seen[1].envelope.clone();
    let refused = admit(
        &worker_verifier(&issuer),
        &altered,
        br#"{"workflow_id":"wf-2"}"#,
    );
    assert!(refused.is_err(), "an altered body is refused: {refused:?}");
}

/// A worker that has no keys yet (503), or does not admit the call (401), has
/// read no definition, so core gives it the definition again, and signs each
/// call anew: an envelope is taken once.
#[tokio::test]
async fn a_call_the_worker_did_not_admit_is_made_again() {
    let issuer = issuer();
    let slot = WorkerCallSignerSlot::default();
    slot.set(WorkerCallSigner::new(issuer.clone()));
    let (base, seen) = worker_answering(&[503, 401]);
    let body = br#"{"workflow_id":"wf-1"}"#;

    give_worker_definition(
        &reqwest::Client::new(),
        &slot,
        &format!("{base}/register-workflow"),
        body,
        &[std::time::Duration::from_millis(10); 3],
    )
    .await
    .expect("the third call is taken");

    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3, "a call for each answer");
    let verifier = worker_verifier(&issuer);
    for received in &seen {
        assert_eq!(received.body, body);
        assert_eq!(
            admit(&verifier, received, &received.body),
            Ok(ORCHESTRATOR_ROLE.to_string()),
            "each call has an envelope of its own"
        );
    }
}

/// The calls end, and what is then said is that the platform is at fault and
/// the workflow is not. The worker's own words are not passed on.
#[tokio::test]
async fn a_worker_that_never_admits_the_call_is_no_fault_of_the_workflow() {
    let slot = WorkerCallSignerSlot::default();
    slot.set(WorkerCallSigner::new(issuer()));
    for (status, expected) in [
        (401, WorkflowWorkerUnavailable::NotAdmitted),
        (503, WorkflowWorkerUnavailable::NotReady),
    ] {
        let (base, seen) = worker_answering(&[status; 9]);
        let failure = give_worker_definition(
            &reqwest::Client::new(),
            &slot,
            &format!("{base}/register-workflow"),
            b"{}",
            &[std::time::Duration::from_millis(10); 2],
        )
        .await
        .expect_err("never admitted");
        assert_eq!(
            seen.lock().unwrap().len(),
            3,
            "{status}: one call and two more"
        );
        assert_eq!(
            failure.downcast_ref::<WorkflowWorkerUnavailable>(),
            Some(&expected)
        );
        let sentence = failure.to_string();
        assert!(
            sentence.contains("This is not a fault in your workflow."),
            "{sentence}"
        );
        assert!(!sentence.contains("own-words"), "{sentence}");
    }
}

/// The worker's verdict on a definition is the same the next time: it is
/// asked once.
#[tokio::test]
async fn a_definition_the_worker_refused_is_not_given_again() {
    let slot = WorkerCallSignerSlot::default();
    slot.set(WorkerCallSigner::new(issuer()));
    let (base, seen) = worker_answering(&[422]);
    let failure = give_worker_definition(
        &reqwest::Client::new(),
        &slot,
        &format!("{base}/register-workflow"),
        b"{}",
        &[std::time::Duration::from_millis(10); 2],
    )
    .await
    .expect_err("refused");
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(failure.is::<WorkflowDefinitionRefused>(), "{failure}");
}

#[tokio::test]
async fn the_worker_refuses_an_unsigned_call_and_no_signer_sends_none() {
    let issuer = issuer();
    let (base, seen) = worker();
    let http = reqwest::Client::new();
    let url = format!("{base}/register-workflow");

    // An unsigned call, as core made them before: the worker refuses it.
    http.post(&url)
        .body(r#"{"workflow_id":"wf-1"}"#)
        .send()
        .await
        .expect("sent");
    let unsigned = seen.lock().unwrap()[0].clone();
    let refused = admit(&worker_verifier(&issuer), &unsigned, &unsigned.body);
    assert!(
        refused.as_ref().is_err_and(|e| e.starts_with("401")),
        "an unsigned call is refused 401: {refused:?}"
    );

    // With no signer in place yet, the client refuses to send at all.
    let empty = WorkerCallSignerSlot::default();
    let error = signed_worker_request(
        &http,
        &empty,
        reqwest::Method::POST,
        &url,
        Some(b"{}".to_vec()),
    )
    .await
    .expect_err("no signer: nothing is sent");
    assert!(error.to_string().contains("SEAL"), "{error}");
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "nothing more reached the worker"
    );
}
