// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How one model call is bounded and when it is retried (AEGIS ADR-124, the
//! measured Update of 2026-10-01, and the Update of 2026-12-17
//! `update-2026-12-17-bounds-per-alias`: each alias's model entry carries its
//! own `attempt_timeout_secs`, and an attempt that runs it out ends the call).
//!
//! Measured in production: six judgments failed because a stalled call ended
//! only at Workers AI's own 408 after about 235 s, leaving about 64 s of a
//! 300 s judgment for the retry, while the slowest successful answer of 539
//! took 188.4 s. And each context-length 400 from the provider was sent three
//! times, though no retry could change the answer.
//!
//! Each test parses an `llm_selection` block and a provider block as an
//! operator writes them in `aegis-config.yaml`, builds the real
//! `ProviderRegistry` from them, and sends a chat request to a local stand-in
//! that counts the requests it receives and answers each by a script: stall
//! for a time, then answer with a status and a body. No request leaves the
//! loopback interface.

use aegis_orchestrator_core::domain::llm::{
    ChatMessage, ChatResponse, GenerationOptions, LLMError,
};
use aegis_orchestrator_core::domain::node_config::{
    LLMProviderConfig, LLMSelection, NodeConfigManifest,
};
use aegis_orchestrator_core::infrastructure::llm::ProviderRegistry;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use axum::Router;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// One scripted answer of the stand-in: wait `stall`, then answer `status`
/// with `body`.
#[derive(Clone)]
struct Answer {
    stall: Duration,
    status: u16,
    body: String,
}

fn ok_answer(after: Duration) -> Answer {
    Answer {
        stall: after,
        status: 200,
        body: serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })
        .to_string(),
    }
}

fn error_answer(status: u16, body: &str) -> Answer {
    Answer {
        stall: Duration::ZERO,
        status,
        body: body.to_string(),
    }
}

/// Serve an OpenAI-compatible `/v1/chat/completions` on a loopback port. The
/// n-th request (from 0) gets `script[n]`, or the last entry once the script
/// is spent. Returns the provider endpoint and the request counter.
async fn stand_in(script: Vec<Answer>) -> (String, Arc<AtomicUsize>) {
    assert!(!script.is_empty(), "the stand-in needs at least one answer");
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    let script = Arc::new(script);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let counter = counter.clone();
            let script = script.clone();
            async move {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                let answer = script[n.min(script.len() - 1)].clone();
                tokio::time::sleep(answer.stall).await;
                (
                    StatusCode::from_u16(answer.status).expect("a valid status"),
                    [("content-type", "application/json")],
                    answer.body,
                )
                    .into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener address");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve stand-in");
    });
    (format!("http://{addr}/v1"), count)
}

/// The registry an operator's configuration builds: one openai-compatible
/// provider on the stand-in mapping the aliases `default` and `judge`, each
/// entry with the `attempt_timeout_secs` given, which every chat entry must
/// carry, and the `llm_selection` block as written.
fn registry_with(
    endpoint: &str,
    default_attempt: u64,
    judge_attempt: u64,
    llm_selection_yaml: &str,
) -> ProviderRegistry {
    let bound = |secs: u64| format!("    attempt_timeout_secs: {secs}\n");
    let provider: LLMProviderConfig = serde_yaml::from_str(&format!(
        r#"name: workers-ai
type: openai-compatible
endpoint: "{endpoint}"
api_key: "test-inference-key"
enabled: true
models:
  - alias: "default"
    model: "@cf/zai-org/glm-5.3-flash"
    capabilities: ["chat"]
    context_window: 8192
{default_bound}  - alias: "judge"
    model: "@cf/google/gemma-4-26b-a4b-it"
    capabilities: ["chat"]
    context_window: 8192
{judge_bound}"#,
        default_bound = bound(default_attempt),
        judge_bound = bound(judge_attempt),
    ))
    .expect("the provider block parses");
    let selection: LLMSelection =
        serde_yaml::from_str(llm_selection_yaml).expect("the llm_selection block parses");
    let mut manifest = NodeConfigManifest::default();
    manifest.spec.llm_providers = vec![provider];
    manifest.spec.llm_selection = selection;
    manifest
        .validate()
        .expect("the configuration under test is valid");
    ProviderRegistry::from_config(&manifest).expect("registry builds")
}

/// [`registry_with`], `default` bounded by `default_attempt` and `judge` by
/// production's 480 s.
fn registry(endpoint: &str, default_attempt: u64) -> ProviderRegistry {
    registry_with(endpoint, default_attempt, 480, SELECTION)
}

/// A bound no test's stand-in comes near, for the tests of what is retried.
const LONG_BOUND: u64 = 600;

/// The `llm_selection` block of every test: three attempts, a short delay.
const SELECTION: &str = "max_retries: 3\nretry_delay_ms: 10\n";

async fn chat_on(registry: &ProviderRegistry, alias: &str) -> Result<ChatResponse, LLMError> {
    let messages = [ChatMessage {
        role: "user".to_string(),
        content: "hello".into(),
        tool_call_id: None,
        tool_calls: None,
    }];
    registry
        .generate_chat(alias, &messages, &[], &GenerationOptions::default())
        .await
}

async fn chat(registry: &ProviderRegistry) -> Result<ChatResponse, LLMError> {
    chat_on(registry, "default").await
}

fn assert_ok(res: &Result<ChatResponse, LLMError>) {
    match res {
        Ok(ChatResponse::FinalText(r)) => assert_eq!(r.text, "ok"),
        other => panic!("the stand-in's answer must come back as final text, got {other:?}"),
    }
}

// ── Item 1: one attempt is bounded by its alias's attempt_timeout_secs ─────

/// An attempt that runs out its alias's bound ends the call with the
/// timeout error and is not sent again to the same model: a model that ran
/// to its bound once is likely to again (ADR-124, Update of 2026-12-17,
/// clause 2). The stand-in stalls 8 s on the first request and would answer
/// at once on a second.
#[tokio::test]
async fn a_timed_out_attempt_ends_the_call_and_is_not_sent_again() {
    let (endpoint, count) = stand_in(vec![
        ok_answer(Duration::from_secs(8)),
        ok_answer(Duration::ZERO),
    ])
    .await;
    let registry = registry(&endpoint, 1);

    let start = Instant::now();
    let res = chat(&registry).await;
    let elapsed = start.elapsed();

    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "the timed-out attempt is not sent again to the same model; the call returned {res:?}"
    );
    let err = res.expect_err("a timed-out attempt ends the call");
    let msg = err.to_string();
    assert!(
        msg.contains("attempt timeout after 1s")
            && msg.contains("default")
            && msg.contains("glm-5.3-flash"),
        "the error names the bound, the alias and the model, got: {msg}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "the call ends at the alias's 1 s bound, not at the stand-in's 8 s: {elapsed:?}"
    );
}

/// One alias's bound is its own: `judge`, bounded at 6 s, waits out a 3 s
/// answer while `default` is bounded at 1 s.
#[tokio::test]
async fn a_slow_alias_is_waited_for_to_its_own_bound() {
    let (endpoint, count) = stand_in(vec![ok_answer(Duration::from_secs(3))]).await;
    let registry = registry_with(&endpoint, 1, 6, SELECTION);

    let start = Instant::now();
    let res = chat_on(&registry, "judge").await;
    let elapsed = start.elapsed();

    assert_ok(&res);
    assert_eq!(count.load(Ordering::SeqCst), 1, "one request, no retry");
    assert!(
        elapsed >= Duration::from_secs(3),
        "the slow answer is waited for: {elapsed:?}"
    );
}

/// No node-wide budget ends a call: an answer at 31 s, inside its alias's
/// 40 s bound, comes back, where the old node-wide 30 s default ended it.
#[tokio::test]
async fn no_node_wide_budget_ends_a_call_inside_its_aliass_bound() {
    let (endpoint, count) = stand_in(vec![ok_answer(Duration::from_secs(31))]).await;
    let registry = registry(&endpoint, 40);

    let res = chat(&registry).await;

    assert_ok(&res);
    assert_eq!(count.load(Ordering::SeqCst), 1, "one request, no retry");
}

/// A 5xx is still retried under an attempt bound: the provider's 500 comes
/// back once and the call succeeds on the second request.
#[tokio::test]
async fn a_5xx_is_retried_under_an_attempt_bound() {
    let (endpoint, count) = stand_in(vec![
        error_answer(500, r#"{"errors":[{"message":"transient"}]}"#),
        ok_answer(Duration::ZERO),
    ])
    .await;
    let registry = registry(&endpoint, 5);

    let res = chat(&registry).await;

    assert_ok(&res);
    assert_eq!(
        count.load(Ordering::SeqCst),
        2,
        "one failed request, one retry"
    );
}

// ── Item 2: a provider's 400 is not retried ─────────────────────────────────

/// Workers AI's refusal of a prompt longer than the model's window, as R2
/// received it 21 times.
const CONTEXT_LENGTH_400: &str = r#"{"errors":[{"message":"AiError: Bad input: maximum context length is 262144 tokens. However, you requested 16384 output tokens and your prompt contains at least 245761 input tokens."}],"success":false}"#;

/// A 400 cannot succeed on a retry: the stand-in answers every request with
/// the same 400, and the call fails after one request, with the provider's
/// message in the error.
#[tokio::test]
async fn a_provider_400_fails_at_once_with_the_providers_message() {
    let (endpoint, count) = stand_in(vec![error_answer(400, CONTEXT_LENGTH_400)]).await;
    let registry = registry(&endpoint, LONG_BOUND);

    let res = chat(&registry).await;

    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "a 400 is sent once, not retried; the call returned {res:?}"
    );
    let err = res.expect_err("a 400 fails the call");
    let msg = err.to_string();
    assert!(
        msg.contains("400") && msg.contains("maximum context length is 262144 tokens"),
        "the error carries the status and the provider's message, got: {msg}"
    );
}

/// The failures a retry can cure are still retried: a 408, a 429, a 500 and
/// a 503 each come back once and the call succeeds on the second request.
#[tokio::test]
async fn a_408_a_429_and_a_5xx_are_still_retried() {
    for status in [408_u16, 429, 500, 503] {
        let (endpoint, count) = stand_in(vec![
            error_answer(status, r#"{"errors":[{"message":"transient"}]}"#),
            ok_answer(Duration::ZERO),
        ])
        .await;
        let registry = registry(&endpoint, LONG_BOUND);

        let res = chat(&registry).await;

        assert!(
            matches!(&res, Ok(ChatResponse::FinalText(r)) if r.text == "ok"),
            "HTTP {status} must be retried to the answer, got {res:?}"
        );
        assert_eq!(
            count.load(Ordering::SeqCst),
            2,
            "HTTP {status}: one failed request, one retry"
        );
    }
}
