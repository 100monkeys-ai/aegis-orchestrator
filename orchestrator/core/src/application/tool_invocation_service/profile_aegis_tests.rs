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

// ---------------------------------------------------------------------------
// A key's or connection's profile governs every tool, and a call's
// `_meta.profile` only narrows it (ADR-140 Updates, 2026-12-13, D-b revised
// item 1 (a)).
// ---------------------------------------------------------------------------

const WORKFLOW_RUN: &str = "aegis.workflow.run";
const TASK_EXECUTE: &str = "aegis.task.execute";
/// The one binding "Fundraising" chooses.
const FUNDRAISING_BINDING: &str = "7c1d1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";

/// `USER`'s two profiles: "Fundraising", whose list names
/// `aegis.host_state.plan` and the two starting tools, and "100monkeys",
/// whose list names those and apply.
struct TwoProfiles {
    fundraising: uuid::Uuid,
    monkeys: uuid::Uuid,
}

impl TwoProfiles {
    fn tools_of(&self, person: Option<&str>, id: uuid::Uuid) -> Result<&[&str], ProfileError> {
        if person != Some(USER) {
            return Err(ProfileError::NotFound);
        }
        if id == self.fundraising {
            Ok(&[PLAN, WORKFLOW_RUN, TASK_EXECUTE])
        } else if id == self.monkeys {
            Ok(&[PLAN, APPLY, WORKFLOW_RUN, TASK_EXECUTE])
        } else {
            Err(ProfileError::NotFound)
        }
    }
}

#[async_trait]
impl RunProfiles for TwoProfiles {
    async fn name_of(&self, _: &TenantId, person: Option<&str>, id: uuid::Uuid) -> Option<String> {
        self.tools_of(person, id).ok()?;
        Some(if id == self.fundraising {
            "Fundraising".to_string()
        } else {
            "100monkeys".to_string()
        })
    }
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, ProfileError> {
        self.tools_of(person, id)?;
        Ok(if id == self.fundraising {
            json!({ "imap": [FUNDRAISING_BINDING] })
                .as_object()
                .unwrap()
                .clone()
        } else {
            serde_json::Map::new()
        })
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<ProfileAdmission, ProfileError> {
        let tools = self.tools_of(person, id)?;
        Ok(ProfileAdmission {
            tools: ToolAllowList(
                tools
                    .iter()
                    .map(|t| ToolPattern::parse(t).unwrap())
                    .collect(),
            ),
            families: vec![],
        })
    }
}

/// The gate harness over [`TwoProfiles`]; answers the harness and the
/// profiles.
async fn on_two_profiles() -> (Harness, uuid::Uuid, uuid::Uuid) {
    let mut h = harness().await;
    let (fundraising, monkeys) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    h.service = h.service.with_profiles(Arc::new(TwoProfiles {
        fundraising,
        monkeys,
    }));
    (h, fundraising, monkeys)
}

/// One call of `tool` on a session attested by an API key on `key`, its
/// payload's `_meta.profile` naming `meta`.
async fn keyed(
    h: &Harness,
    key: Option<uuid::Uuid>,
    meta: Option<uuid::Uuid>,
    tool: &str,
) -> Result<Value, SealSessionError> {
    let token = h
        .session_by(
            ExecutionId::new(),
            crate::domain::seal_session::AttestingCredential::ApiKey { profile: key },
        )
        .await;
    h.route_tool(
        &token,
        tool,
        json!({ "name": "web" }),
        meta.map(|profile| json!({ "profile": profile.to_string() })),
    )
    .await
}

/// A key on a profile, its call carrying no `_meta`, is governed by the
/// key's profile for an `aegis` tool: one it lists is admitted, one it does
/// not list is refused 403 `TOOL_NOT_IN_PROFILE`.
#[tokio::test]
async fn a_keys_profile_governs_an_aegis_tool_called_with_no_meta() {
    let (h, fundraising, _) = on_two_profiles().await;
    let refused = keyed(&h, Some(fundraising), None, APPLY).await;
    assert!(
        not_in_profile(&refused),
        "a key on Fundraising, which does not list {APPLY}, was let through: {refused:?}"
    );
    assert_eq!(
        refused.as_ref().err().map(|e| e.refusal().http_status),
        Some(403)
    );
    let admitted = keyed(&h, Some(fundraising), None, PLAN).await;
    assert!(
        !not_in_profile(&admitted),
        "a key on Fundraising, which lists {PLAN}, was refused it: {admitted:?}"
    );
}

/// The coordinator's test: a key on "Fundraising" sending `_meta.profile`
/// = "100monkeys" gets only Fundraising's tools. A tool in 100monkeys and
/// not in Fundraising is refused; a tool in both is admitted.
#[tokio::test]
async fn a_meta_profile_only_narrows_the_keys_profile() {
    let (h, fundraising, monkeys) = on_two_profiles().await;
    let widened = keyed(&h, Some(fundraising), Some(monkeys), APPLY).await;
    assert!(
        not_in_profile(&widened),
        "a key on Fundraising widened itself to {APPLY} by _meta.profile = 100monkeys: \
         {widened:?}"
    );
    let both = keyed(&h, Some(fundraising), Some(monkeys), PLAN).await;
    assert!(
        !not_in_profile(&both),
        "{PLAN}, in both profiles, was refused: {both:?}"
    );
    // Narrowing still narrows: a key on 100monkeys naming Fundraising.
    let narrowed = keyed(&h, Some(monkeys), Some(fundraising), APPLY).await;
    assert!(not_in_profile(&narrowed), "{narrowed:?}");
}

/// A caller with no profile at all (a key with none, no `_meta.profile`,
/// no run) is unchanged by this step: no profile refuses it.
#[tokio::test]
async fn a_caller_with_no_profile_at_all_is_not_refused_by_a_profile() {
    let (h, _, _) = on_two_profiles().await;
    let answer = keyed(&h, None, None, APPLY).await;
    assert!(!not_in_profile(&answer), "{answer:?}");
}

// ---------------------------------------------------------------------------
// The interim refusal: a call that starts a run or stores a profile may not
// name a profile other than the one it runs under (the coordinator's ruling
// of 2026-12-13, closing #587's open questions 1 and 2).
// ---------------------------------------------------------------------------

/// Whether `answer` is the refusal of a call naming a profile other than
/// the one it runs under.
fn names_another_profile(answer: &Result<Value, SealSessionError>) -> bool {
    matches!(answer, Err(e) if e.to_string().contains("but it runs under profile"))
}

/// One starting call of `tool` with `args` on a key on `key`, its
/// `_meta.profile` naming `meta`.
async fn keyed_start(
    h: &Harness,
    key: uuid::Uuid,
    meta: uuid::Uuid,
    tool: &str,
    args: Value,
) -> Result<Value, SealSessionError> {
    let token = h
        .session_by(
            ExecutionId::new(),
            crate::domain::seal_session::AttestingCredential::ApiKey { profile: Some(key) },
        )
        .await;
    h.route_tool(
        &token,
        tool,
        args,
        Some(json!({ "profile": meta.to_string() })),
    )
    .await
}

/// A key on "Fundraising" sending `_meta.profile` = "100monkeys" to a tool
/// that starts a run is refused before anything starts, is held or asks
/// its person: `aegis.workflow.run`, and the gated `aegis.task.execute`.
#[tokio::test]
async fn a_key_naming_another_profile_starts_nothing() {
    let (h, fundraising, monkeys) = on_two_profiles().await;
    let run = keyed_start(
        &h,
        fundraising,
        monkeys,
        WORKFLOW_RUN,
        json!({ "name": "triage" }),
    )
    .await;
    assert!(
        names_another_profile(&run),
        "{WORKFLOW_RUN} on a key on Fundraising naming 100monkeys was not refused: {run:?}"
    );
    let task = keyed_start(&h, fundraising, monkeys, TASK_EXECUTE, h.args("b-1")).await;
    assert!(
        names_another_profile(&task),
        "{TASK_EXECUTE} on a key on Fundraising naming 100monkeys was not refused: {task:?}"
    );
    assert!(h.started().is_empty(), "a run started: {:?}", h.started());
    assert!(h.rows().await.is_empty(), "its person was asked");
}

/// The same key naming its own profile starts as before: the gated
/// `aegis.task.execute` waits for its person, and `aegis.workflow.run` is
/// not refused for its profile.
#[tokio::test]
async fn a_key_naming_its_own_profile_starts_as_before() {
    let (h, fundraising, _) = on_two_profiles().await;
    let run = keyed_start(
        &h,
        fundraising,
        fundraising,
        WORKFLOW_RUN,
        json!({ "name": "triage" }),
    )
    .await;
    assert!(
        !names_another_profile(&run) && !not_in_profile(&run),
        "{run:?}"
    );
    let task = keyed_start(&h, fundraising, fundraising, TASK_EXECUTE, h.args("b-1"))
        .await
        .expect("the gated start answers");
    assert_eq!(task["status"], "approval_pending", "{task}");
}

/// Whether `answer` is the refusal of a call naming its own connections
/// while it runs under a profile.
fn names_its_own_connections(answer: &Result<Value, SealSessionError>) -> bool {
    matches!(answer, Err(e) if e.to_string().contains("names its own connections"))
}

/// A key on "Fundraising" whose starting call names its own `contexts`
/// with a binding the profile does not choose is refused before anything
/// starts, is held or asks its person; an empty `contexts` names none and
/// starts as before.
#[tokio::test]
async fn a_key_naming_its_own_connections_starts_nothing() {
    let (h, fundraising, _) = on_two_profiles().await;
    let contexts = json!({ "imap": "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e" });
    let run = keyed_start(
        &h,
        fundraising,
        fundraising,
        WORKFLOW_RUN,
        json!({ "name": "triage", "contexts": contexts }),
    )
    .await;
    assert!(names_its_own_connections(&run), "{run:?}");
    let mut args = h.args("b-1");
    args["contexts"] = contexts.clone();
    let token = h
        .session_by(
            ExecutionId::new(),
            crate::domain::seal_session::AttestingCredential::ApiKey {
                profile: Some(fundraising),
            },
        )
        .await;
    let task = h.route_tool(&token, TASK_EXECUTE, args, None).await;
    assert!(names_its_own_connections(&task), "{task:?}");
    assert!(h.started().is_empty(), "a run started: {:?}", h.started());
    assert!(h.rows().await.is_empty(), "its person was asked");

    let mut empty = h.args("b-1");
    empty["contexts"] = json!({});
    let plain = h
        .route_tool(&token, TASK_EXECUTE, empty, None)
        .await
        .expect("an empty contexts starts as before");
    assert_eq!(plain["status"], "approval_pending", "{plain}");
}

/// Under ADR-140 D10 a run or schedule keeps a profile or raw bindings,
/// never both, so even a `contexts` naming only a binding the key's profile
/// chooses would leave the profile behind: refused the same way.
#[tokio::test]
async fn a_key_naming_a_subset_of_its_profiles_connections_is_refused_too() {
    let (h, fundraising, _) = on_two_profiles().await;
    let run = keyed_start(
        &h,
        fundraising,
        fundraising,
        WORKFLOW_RUN,
        json!({ "name": "triage", "contexts": { "imap": FUNDRAISING_BINDING } }),
    )
    .await;
    assert!(names_its_own_connections(&run), "{run:?}");
    assert!(h.started().is_empty() && h.rows().await.is_empty());
}
