// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Every profile governs the `aegis` family (P1, least permissions): an
//! `aegis.` tool is admitted only by an `aegis` pattern of the profile's
//! allow-list, the empty list included. Driven through the real
//! `ToolInvocationService`: the SEAL invoke path
//! (`invoke_tool_with_meta`) and a REST action route sent a signed envelope
//! (`sealed::route_action`), a conversation's call naming its profile in
//! `_meta.profile`.

use super::approval_gate_tests::{harness, Harness, USER};
use super::*;
use crate::api::rest::sealed::route_action;
use crate::application::profile_service::{ProfileAdmission, ProfileError, RunProfiles};
use crate::domain::execution::ExecutionId;
use crate::domain::profile::{ToolAllowList, ToolPattern};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::json;

const APPLY: &str = "aegis.host_state.apply";
const PLAN: &str = "aegis.host_state.plan";

/// `USER`'s one profile over a mailbox, its allow-list a test's.
struct AegisProfile {
    id: uuid::Uuid,
    tools: Vec<ToolPattern>,
}

impl AegisProfile {
    fn live(&self, person: Option<&str>, id: uuid::Uuid) -> Result<(), ProfileError> {
        if id == self.id && person == Some(USER) {
            Ok(())
        } else {
            Err(ProfileError::NotFound)
        }
    }
}

#[async_trait]
impl RunProfiles for AegisProfile {
    async fn name_of(&self, _: &TenantId, person: Option<&str>, id: uuid::Uuid) -> Option<String> {
        self.live(person, id).ok().map(|()| "Ops".to_string())
    }
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, ProfileError> {
        self.live(person, id)?;
        Ok(serde_json::Map::new())
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<ProfileAdmission, ProfileError> {
        self.live(person, id)?;
        Ok(ProfileAdmission {
            tools: ToolAllowList(self.tools.clone()),
            families: vec!["mail".to_string()],
        })
    }
}

/// The gate harness (its session's context admits `aegis.*`) on a profile
/// whose allow-list is `tools`; answers the harness and the profile's id.
async fn on_profile(tools: &[&str]) -> (Harness, uuid::Uuid) {
    let mut h = harness().await;
    let id = uuid::Uuid::new_v4();
    h.service = h.service.with_profiles(Arc::new(AegisProfile {
        id,
        tools: tools
            .iter()
            .map(|t| ToolPattern::parse(t).unwrap())
            .collect(),
    }));
    (h, id)
}

/// One conversation's call of `tool` on a profile listing `tools`, through
/// `POST /v1/seal/invoke`'s pipeline.
async fn invoked(tools: &[&str], tool: &str) -> Result<Value, SealSessionError> {
    let (h, profile) = on_profile(tools).await;
    let token = h.session_for(ExecutionId::new()).await;
    h.route_tool(
        &token,
        tool,
        json!({ "name": "web" }),
        Some(json!({ "profile": profile.to_string() })),
    )
    .await
}

fn not_in_profile(answer: &Result<Value, SealSessionError>) -> bool {
    matches!(answer, Err(e) if e.refusal().code == "TOOL_NOT_IN_PROFILE")
}

/// A profile with no `aegis` pattern, its list empty or naming another
/// family, refuses `aegis.host_state.apply` on the SEAL invoke path.
#[tokio::test]
async fn a_profile_with_no_aegis_pattern_refuses_an_aegis_tool_over_seal_invoke() {
    let mut admitted = Vec::new();
    for tools in [&[][..], &["mail.*"][..]] {
        let answer = invoked(tools, APPLY).await;
        if !not_in_profile(&answer) {
            admitted.push(format!("{tools:?}: {answer:?}"));
        }
    }
    assert!(
        admitted.is_empty(),
        "a profile with no aegis pattern let {APPLY} through: {admitted:?}"
    );
}

/// Selected: `["aegis.host_state.plan"]` admits plan and refuses apply;
/// both named admits both. There is no All: a stored `aegis.*` admits
/// neither.
#[tokio::test]
async fn an_aegis_pattern_admits_what_it_names_over_seal_invoke() {
    assert!(
        !not_in_profile(&invoked(&[PLAN], PLAN).await),
        "a profile naming {PLAN} refused it"
    );
    assert!(
        not_in_profile(&invoked(&[PLAN], APPLY).await),
        "a profile naming only {PLAN} let {APPLY} through"
    );
    for tool in [PLAN, APPLY] {
        assert!(
            !not_in_profile(&invoked(&[PLAN, APPLY], tool).await),
            "a profile naming both refused {tool}"
        );
        assert!(
            not_in_profile(&invoked(&["aegis.*"], tool).await),
            "a profile holding aegis.* let {tool} through"
        );
    }
}

/// A REST action route sent a signed envelope runs the same pipeline: a
/// profile with no `aegis` pattern refuses `aegis.host_state.apply` there,
/// in the invoke route's shape (403 `TOOL_NOT_IN_PROFILE`).
#[tokio::test]
async fn a_profile_with_no_aegis_pattern_refuses_an_aegis_tool_over_a_rest_action_route() {
    use base64::Engine as _;
    use ed25519_dalek::{Signer, SigningKey};
    for tools in [&[][..], &["mail.*"][..]] {
        let (h, profile) = on_profile(tools).await;
        let key = SigningKey::from_bytes(&[9u8; 32]);
        let token = h
            .session_keyed(ExecutionId::new(), key.verifying_key().as_bytes().to_vec())
            .await;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": APPLY,
                "arguments": { "name": "web" },
                "_meta": { "profile": profile.to_string() },
            },
        });
        let timestamp = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let signed_at = chrono::DateTime::parse_from_rfc3339(&timestamp)
            .unwrap()
            .with_timezone(&Utc);
        let message =
            crate::infrastructure::seal::envelope::canonical_message(&token, &payload, signed_at)
                .unwrap();
        let body = json!({
            "protocol": "seal/v1",
            "security_token": token,
            "signature": base64::engine::general_purpose::STANDARD
                .encode(key.sign(&message).to_bytes()),
            "payload": payload,
            "timestamp": timestamp,
        });
        let response = route_action(
            Some(&h.service),
            APPLY,
            &[("name", "web")],
            body.to_string().as_bytes(),
        )
        .await;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            (status.as_u16(), answer["error"]["code"].clone()),
            (403, json!("TOOL_NOT_IN_PROFILE")),
            "{tools:?}: a profile with no aegis pattern let {APPLY} through the REST route: {answer}"
        );
    }
}

/// One conversation's call of `tool` with `args` on a profile listing
/// `tools`; answers the call and the profile's id.
async fn invoked_with(
    tools: &[&str],
    tool: &str,
    args: Value,
) -> (Result<Value, SealSessionError>, uuid::Uuid) {
    let (h, profile) = on_profile(tools).await;
    let token = h.session_for(ExecutionId::new()).await;
    let answer = h
        .route_tool(
            &token,
            tool,
            args,
            Some(json!({ "profile": profile.to_string() })),
        )
        .await;
    (answer, profile)
}

/// `error.needs` of a refusal, as the invoke route answers it.
fn needs_of(answer: &Result<Value, SealSessionError>) -> Value {
    match answer {
        Err(e) => serde_json::to_value(&e.refusal().needs).unwrap(),
        Ok(value) => panic!("the call was admitted: {value}"),
    }
}

/// A preset's tool refused: `needs` names the profile's page and carries
/// the typed body, its preset and one click.
#[tokio::test]
async fn a_refused_preset_tool_carries_its_aegis_access() {
    let (answer, id) = invoked_with(&["aegis.task.list"], PLAN, json!({ "name": "web" })).await;
    assert!(not_in_profile(&answer), "{answer:?}");
    assert_eq!(
        needs_of(&answer),
        json!({
            "family": "profile",
            "page": format!("/vault/profiles/{id}"),
            "kind": "aegis_access",
            "tool": PLAN,
            "profile": { "id": id.to_string(), "name": "Ops" },
            "preset": "infrastructure",
            "one_click": true,
            "suggested_presets": ["infrastructure"],
        })
    );
}

/// A tool no preset holds (a reveal) is refused with no preset and no one
/// click.
#[tokio::test]
async fn a_refused_reveal_is_never_one_click() {
    let (answer, id) = invoked_with(
        &["aegis.task.list"],
        "aegis.secret.reveal",
        json!({ "path": "secrets/x" }),
    )
    .await;
    assert!(not_in_profile(&answer), "{answer:?}");
    let needs = needs_of(&answer);
    assert_eq!(
        (
            needs["kind"].clone(),
            needs["profile"]["id"].clone(),
            needs["preset"].clone(),
            needs["one_click"].clone(),
            needs.get("first_time").cloned(),
            needs["suggested_presets"].clone(),
        ),
        (
            json!("aegis_access"),
            json!(id.to_string()),
            Value::Null,
            json!(false),
            None,
            json!([]),
        ),
        "{needs}"
    );
}

/// A profile with no `aegis` entry at all is offered platform and run
/// together, with the refused tool's own preset.
#[tokio::test]
async fn a_first_aegis_refusal_offers_platform_and_run() {
    let (answer, _) = invoked_with(&["mail.*"], APPLY, json!({ "name": "web" })).await;
    let needs = needs_of(&answer);
    assert_eq!(
        (
            needs["first_time"].clone(),
            needs["preset"].clone(),
            needs["suggested_presets"].clone()
        ),
        (
            json!(true),
            json!("infrastructure"),
            json!(["platform", "run", "infrastructure"])
        ),
        "{needs}"
    );
}

/// A context named `name` admitting exactly `patterns`.
fn context_named(
    name: &str,
    patterns: &[&str],
) -> crate::domain::security_context::SecurityContext {
    crate::domain::security_context::SecurityContext {
        name: name.to_string(),
        description: "test".to_string(),
        capabilities: patterns
            .iter()
            .map(|pattern| crate::domain::security_context::Capability {
                tool_pattern: pattern.to_string(),
                path_allowlist: None,
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: None,
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
            })
            .collect(),
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: Utc::now(),
            updated_at: Utc::now(),
            version: 1,
        },
    }
}

const ATTACHMENT_READ: &str = "aegis.attachment.read";

/// A call of `aegis.attachment.read` on a profile listing `tools`, in a
/// session evaluated against `context`.
async fn attachment_read_in(
    tools: &[&str],
    context: crate::domain::security_context::SecurityContext,
) -> Result<Value, SealSessionError> {
    let (h, profile) = on_profile(tools).await;
    let token = h.session_in(ExecutionId::new(), vec![], context).await;
    h.route_tool(
        &token,
        ATTACHMENT_READ,
        json!({ "attachment_id": "a-1" }),
        Some(json!({ "profile": profile.to_string() })),
    )
    .await
}

fn refused_by_context(answer: &Result<Value, SealSessionError>) -> bool {
    matches!(answer, Err(SealSessionError::PolicyViolation(_)))
}

/// A profile may hold a tool only its owner's runs' context admits; a chat
/// call in the owner's tier context is still refused, by the context.
#[tokio::test]
async fn a_runs_only_tool_is_refused_in_chat_by_the_context() {
    let answer = attachment_read_in(
        &[ATTACHMENT_READ],
        context_named("zaru-business", &["aegis.task.list", "mail.*"]),
    )
    .await;
    assert!(refused_by_context(&answer), "{answer:?}");
}

/// A system-agent run under `aegis-system-agent-runtime` on that profile is
/// admitted; on a profile that does not list it, refused by the profile.
#[tokio::test]
async fn a_runs_only_tool_is_admitted_in_a_run_only_on_a_profile_listing_it() {
    let runtime = || {
        context_named(
            crate::domain::schedule::SCHEDULED_RUN_SECURITY_CONTEXT,
            &[ATTACHMENT_READ, "aegis.task.list"],
        )
    };
    let listed = attachment_read_in(&[ATTACHMENT_READ], runtime()).await;
    assert!(
        !refused_by_context(&listed) && !not_in_profile(&listed),
        "a run on a profile listing {ATTACHMENT_READ} was refused: {listed:?}"
    );
    let unlisted = attachment_read_in(&["aegis.task.list"], runtime()).await;
    assert!(not_in_profile(&unlisted), "{unlisted:?}");
}
