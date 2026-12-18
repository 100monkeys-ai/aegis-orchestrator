// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Nothing is deleted, and a Zaru chat builds by generation (AEGIS ADR-148,
//! its Update of 2026-12-16).
//!
//! - The catalogue holds no `aegis.agent.delete` or `aegis.workflow.delete`;
//!   it holds `archive`, `unarchive` and `versions` for both. `archive`
//!   and `unarchive` are in the `authoring` preset, `versions` in
//!   `platform`; `promote` and `demote` are granted by name only.
//! - A call attested by the person's own session token (a Zaru chat turn)
//!   that would create or change an agent or workflow directly is refused
//!   `GENERATE_ONLY_IN_CHAT` before anything runs; an API key's or MCP
//!   connection's call, and a run's own, are not. Reads stay open.

use super::approval_gate_tests::harness;
use crate::domain::execution::ExecutionId;
use crate::domain::seal_session::{AttestingCredential, SealSessionError};
use crate::infrastructure::tool_router::ToolRouter;
use serde_json::json;

/// The tools a chat turn may not call: each would create or change an
/// agent or workflow without generation.
const CHAT_REFUSED: [&str; 12] = [
    "aegis.agent.create",
    "aegis.agent.update",
    "aegis.agent.archive",
    "aegis.agent.unarchive",
    "aegis.agent.promote",
    "aegis.agent.demote",
    "aegis.workflow.create",
    "aegis.workflow.update",
    "aegis.workflow.archive",
    "aegis.workflow.unarchive",
    "aegis.workflow.promote",
    "aegis.workflow.demote",
];

const CHAT_SENTENCE: &str = "In a Zaru chat, agents and workflows are created and changed by generation: call aegis.agent.generate or aegis.workflow.generate and say what to build or change.";

fn catalogue() -> Vec<String> {
    ToolRouter::builtin_dispatchers()
        .into_iter()
        .map(|d| d.name)
        .collect()
}

#[test]
fn the_catalogue_holds_no_delete_and_holds_archive_unarchive_versions_and_promotion() {
    let names = catalogue();
    for gone in ["aegis.agent.delete", "aegis.workflow.delete"] {
        assert!(!names.iter().any(|n| n == gone), "{gone} is still a tool");
    }
    for tool in [
        "aegis.agent.archive",
        "aegis.agent.unarchive",
        "aegis.agent.versions",
        "aegis.workflow.archive",
        "aegis.workflow.unarchive",
        "aegis.workflow.versions",
        "aegis.agent.promote",
        "aegis.agent.demote",
        "aegis.workflow.promote",
        "aegis.workflow.demote",
    ] {
        assert!(names.iter().any(|n| n == tool), "{tool} is not a tool");
    }
}

#[test]
fn archive_is_authoring_versions_is_platform_and_promotion_is_by_name() {
    use crate::domain::aegis_presets::preset_of;
    for tool in [
        "aegis.agent.archive",
        "aegis.agent.unarchive",
        "aegis.workflow.archive",
        "aegis.workflow.unarchive",
    ] {
        assert_eq!(preset_of(tool), Some("authoring"), "{tool}");
    }
    for tool in ["aegis.agent.versions", "aegis.workflow.versions"] {
        assert_eq!(preset_of(tool), Some("platform"), "{tool}");
        assert!(ToolRouter::builtin_is_read_only(tool), "{tool}");
    }
    for tool in [
        "aegis.agent.promote",
        "aegis.agent.demote",
        "aegis.workflow.promote",
        "aegis.workflow.demote",
    ] {
        assert_eq!(preset_of(tool), None, "{tool}");
    }
}

fn is_chat_refusal(answer: &Result<serde_json::Value, SealSessionError>) -> bool {
    matches!(answer, Err(e) if e.refusal().code == "GENERATE_ONLY_IN_CHAT")
}

#[tokio::test]
async fn a_chat_turn_is_refused_every_direct_change_with_the_generation_sentence() {
    let h = harness().await;
    let token = h
        .session_by(ExecutionId::new(), AttestingCredential::Interactive)
        .await;
    for tool in CHAT_REFUSED {
        let answer = h.route_tool(&token, tool, json!({}), None).await;
        let Err(e) = &answer else {
            panic!("{tool} was not refused in a chat turn: {answer:?}");
        };
        let refusal = e.refusal();
        assert_eq!(refusal.http_status, 403, "{tool}: {refusal:?}");
        assert_eq!(refusal.code, "GENERATE_ONLY_IN_CHAT", "{tool}: {refusal:?}");
        assert_eq!(refusal.message, CHAT_SENTENCE, "{tool}");
    }
}

#[tokio::test]
async fn a_chat_turn_still_reads() {
    let h = harness().await;
    let token = h
        .session_by(ExecutionId::new(), AttestingCredential::Interactive)
        .await;
    for tool in [
        "aegis.agent.list",
        "aegis.agent.export",
        "aegis.workflow.list",
        "aegis.agent.generate",
    ] {
        let answer = h.route_tool(&token, tool, json!({}), None).await;
        assert!(!is_chat_refusal(&answer), "{tool} was refused: {answer:?}");
    }
}

#[tokio::test]
async fn an_api_keys_call_and_a_runs_own_are_not_refused_as_chat() {
    let h = harness().await;
    for credential in [
        AttestingCredential::ApiKey { profile: None },
        AttestingCredential::Issued,
    ] {
        let token = h.session_by(ExecutionId::new(), credential).await;
        for tool in CHAT_REFUSED {
            let answer = h.route_tool(&token, tool, json!({}), None).await;
            assert!(
                !is_chat_refusal(&answer),
                "{tool} under {credential:?} was refused as a chat turn"
            );
        }
    }
}
