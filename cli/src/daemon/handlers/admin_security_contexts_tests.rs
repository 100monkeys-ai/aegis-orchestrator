// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `GET /v1/admin/security-contexts` and `/{name}` (AEGIS ADR-073, clause
//! 13): who reads the security contexts, that every limit is shown, and what
//! a context that is closed on this node answers.

use std::sync::Arc;

use reqwest::Method;
use serde_json::json;

use super::admin_security_contexts::{admin_security_contexts_router, AdminSecurityContextsState};
use super::test_support::{
    consumer, identity_provider, operator, send, send_with_headers, serve, service_account,
    tenant_user,
};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::node_config::{ClosedContext, SecurityContextDefinition};
use aegis_orchestrator_core::domain::security_context::repository::SecurityContextRepository;
use aegis_orchestrator_core::infrastructure::security_context::InMemorySecurityContextRepository;

const CONTEXTS: &str = "/v1/admin/security-contexts";

/// Two contexts that read, and one that is closed on this node.
async fn served() -> String {
    let contexts = InMemorySecurityContextRepository::new();
    for definition in [
        json!({
            "name": "npm-only",
            "description": "Runs npm",
            "capabilities": [{
                "tool_pattern": "cmd.run",
                "command_allowlist": ["npm"],
                "subcommand_allowlist": { "npm": ["install"] },
                "env_var_denylist": ["NPM_*"],
                "max_concurrent": 1,
            }],
            "deny_list": ["fs.delete"],
        }),
        json!({ "name": "docs" }),
    ] {
        let definition: SecurityContextDefinition = serde_json::from_value(definition).unwrap();
        contexts
            .save(definition.to_security_context())
            .await
            .unwrap();
    }
    contexts
        .close(ClosedContext {
            name: "misspelt".to_string(),
            reason: "unknown field `denylist`".to_string(),
        })
        .await;
    serve(
        admin_security_contexts_router(AdminSecurityContextsState {
            contexts: Arc::new(contexts),
        }),
        Some(identity_provider(&[
            ("admin", operator(AegisRole::Admin), ""),
            ("operator", operator(AegisRole::Operator), ""),
            ("readonly", operator(AegisRole::Readonly), ""),
            ("consumer", consumer("u-1"), ""),
            ("tenant", tenant_user("u-2", "acme"), ""),
            ("service", service_account(), ""),
        ])),
        None,
    )
    .await
}

#[tokio::test]
async fn every_operator_role_reads_the_contexts_and_no_one_else_does() {
    let base = served().await;
    let one = format!("{CONTEXTS}/npm-only");
    for role in ["admin", "operator", "readonly"] {
        let (status, headers, body) =
            send_with_headers(&base, &Method::GET, CONTEXTS, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
        assert_eq!(headers["cache-control"], "no-store", "{role}");
        let names: Vec<&str> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|context| context["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["docs", "npm-only"], "{role}");

        let (status, body) = send(&base, &Method::GET, &one, &None, Some(role)).await;
        assert_eq!(status, 200, "{role}: {body}");
    }
    for path in [CONTEXTS, one.as_str()] {
        for caller in ["consumer", "tenant", "service"] {
            let (status, body) = send(&base, &Method::GET, path, &None, Some(caller)).await;
            assert_eq!(status, 403, "{path} as {caller}: {body}");
            assert_eq!(body["error"], "operator_required", "{caller}");
        }
        let (status, _) = send(&base, &Method::GET, path, &None, None).await;
        assert_eq!(status, 401, "{path}");
    }
}

/// A limit that is not shown would let an operator believe a context wider
/// or narrower than it is.
#[tokio::test]
async fn a_context_is_shown_with_every_limit_it_sets() {
    let base = served().await;
    let path = format!("{CONTEXTS}/npm-only");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("readonly")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["description"], "Runs npm");
    assert_eq!(body["deny_list"], json!(["fs.delete"]));
    let capability = &body["capabilities"][0];
    assert_eq!(capability["tool_pattern"], "cmd.run", "{body}");
    assert_eq!(capability["command_allowlist"], json!(["npm"]));
    assert_eq!(
        capability["subcommand_allowlist"],
        json!({ "npm": ["install"] })
    );
    assert_eq!(capability["env_var_denylist"], json!(["NPM_*"]));
    assert_eq!(capability["max_concurrent"], 1);
    assert!(body["metadata"]["updated_at"].is_string(), "{body}");
}

#[tokio::test]
async fn an_unknown_context_is_not_found_and_a_closed_one_says_why() {
    let base = served().await;
    let path = format!("{CONTEXTS}/nowhere");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 404, "{body}");

    let path = format!("{CONTEXTS}/misspelt");
    let (status, body) = send(&base, &Method::GET, &path, &None, Some("admin")).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], "context_closed", "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("denylist"),
        "{body}"
    );
}

#[tokio::test]
async fn the_contexts_are_only_read_here() {
    let base = served().await;
    let one = format!("{CONTEXTS}/npm-only");
    for path in [CONTEXTS, one.as_str()] {
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            let (status, _) = send(&base, &method, path, &None, Some("admin")).await;
            assert_eq!(status, 405, "{method} {path}");
        }
    }
}
