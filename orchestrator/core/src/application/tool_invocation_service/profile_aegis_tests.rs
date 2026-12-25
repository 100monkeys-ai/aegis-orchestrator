// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Every profile governs the `aegis` family (P1, least permissions): an
//! `aegis.` tool is admitted only by an `aegis` pattern of the profile's
//! allow-list, the empty list included. Driven through the real
//! `ToolInvocationService`: the SEAL invoke path
//! (`invoke_tool_with_meta`) and a REST action route sent a signed envelope
//! (`sealed::route_action`), a conversation's call naming its profile in
//! `_meta.profile`.

use super::approval_gate_tests::{harness, Harness, BOUND_PROFILE, RUN_PROFILE, USER};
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
                env_var_denylist: None,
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
// A run's profiles intersect (ADR-140 Updates, 2026-12-13, D-b revised item
// 4 (d)): a start naming another profile than the one it runs under starts
// on both; a start naming a subset of its profile's connections starts on
// that subset, and one naming a connection outside it is refused.
// ---------------------------------------------------------------------------

/// One starting call of `tool` with `args` on a key on `key`, its
/// `_meta.profile` naming `meta`.
async fn keyed_start(
    h: &Harness,
    key: uuid::Uuid,
    meta: Option<uuid::Uuid>,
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
        meta.map(|meta| json!({ "profile": meta.to_string() })),
    )
    .await
}

/// The approval a gated call is waiting on, approved once; answers the
/// input of the run it started.
async fn approved_start(h: &Harness, pending: Value) -> Value {
    assert_eq!(pending["status"], "approval_pending", "{pending}");
    let id = crate::domain::tool_approval::ToolApprovalId::from_string(
        pending["approval_id"].as_str().expect("approval_id"),
    )
    .unwrap();
    h.decide(id, crate::domain::tool_approval::ToolApprovalDecision::Once)
        .await
        .expect("approved");
    let started = h.started();
    assert_eq!(started.len(), 1, "one run did not start: {started:?}");
    started[0].1.clone()
}

fn profile_of(input: &Value) -> (Option<String>, Vec<String>) {
    let bounds = input["profile_bounds"]
        .as_array()
        .map(|b| {
            b.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    (input["profile"].as_str().map(str::to_string), bounds)
}

/// A key on "Fundraising" sending `_meta.profile` = "100monkeys" (refused
/// under #587) starts a run on both: `aegis.workflow.run` is not refused for
/// its profile, and the gated `aegis.task.execute` is held with the call's
/// profile and its key's as bounds, and runs on both once approved.
#[tokio::test]
async fn a_key_naming_another_profile_starts_a_run_on_both() {
    let (h, fundraising, monkeys) = on_two_profiles().await;
    let run = keyed_start(
        &h,
        fundraising,
        Some(monkeys),
        WORKFLOW_RUN,
        json!({ "name": "triage" }),
    )
    .await;
    assert!(
        !matches!(&run, Err(e) if e.refusal().code == "TOOL_NOT_IN_PROFILE"
            || e.to_string().contains("profile")),
        "{WORKFLOW_RUN} on a key on Fundraising naming 100monkeys was refused: {run:?}"
    );
    let pending = keyed_start(&h, fundraising, Some(monkeys), TASK_EXECUTE, h.args("b-1"))
        .await
        .expect("the gated start answers");
    let rows = h.rows().await;
    assert_eq!(
        rows.iter()
            .map(|r| (r.profile_id, r.profile_bounds.clone()))
            .collect::<Vec<_>>(),
        vec![(Some(monkeys), vec![fundraising])],
        "the held call did not record the profiles governing it"
    );
    let input = approved_start(&h, pending).await;
    assert_eq!(
        profile_of(&input),
        (Some(monkeys.to_string()), vec![fundraising.to_string()]),
        "the run did not start on 100monkeys bounded by Fundraising: {input}"
    );
}

/// A key on "Fundraising" whose start names a subset of the profile's own
/// connections starts on the profile with that subset; the key's profile
/// alone starts on the key's.
#[tokio::test]
async fn a_profile_with_a_subset_of_its_connections_starts_on_that_subset() {
    let (h, fundraising, _) = on_two_profiles().await;
    let mut args = h.args("b-1");
    args["contexts"] = json!({ "imap": FUNDRAISING_BINDING });
    let pending = keyed_start(&h, fundraising, None, TASK_EXECUTE, args)
        .await
        .expect("the gated start answers");
    let input = approved_start(&h, pending).await;
    assert_eq!(
        (profile_of(&input), input["contexts"].clone()),
        (
            (Some(fundraising.to_string()), vec![]),
            json!({ "imap": FUNDRAISING_BINDING })
        ),
        "the run did not carry the profile with the subset: {input}"
    );
}

/// A key on "Fundraising" whose start names a connection the profile does
/// not hold is refused before anything starts, is held or asks its person;
/// an empty `contexts` names none and starts as before.
#[tokio::test]
async fn a_binding_outside_the_profile_is_refused() {
    let (h, fundraising, _) = on_two_profiles().await;
    let outside = json!({ "imap": "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e" });
    let sentence = crate::domain::execution::contexts_outside_profile("Fundraising");
    let run = keyed_start(
        &h,
        fundraising,
        None,
        WORKFLOW_RUN,
        json!({ "name": "triage", "contexts": outside }),
    )
    .await;
    assert!(
        matches!(&run, Err(SealSessionError::InvalidArguments(m)) if *m == sentence),
        "{run:?}"
    );
    let mut args = h.args("b-1");
    args["contexts"] = outside.clone();
    let task = keyed_start(&h, fundraising, None, TASK_EXECUTE, args).await;
    assert!(
        matches!(&task, Err(SealSessionError::InvalidArguments(m)) if *m == sentence),
        "{task:?}"
    );
    assert!(h.started().is_empty(), "a run started: {:?}", h.started());
    assert!(h.rows().await.is_empty(), "its person was asked");

    let mut empty = h.args("b-1");
    empty["contexts"] = json!({});
    let plain = keyed_start(&h, fundraising, None, TASK_EXECUTE, empty)
        .await
        .expect("an empty contexts starts as before");
    assert_eq!(plain["status"], "approval_pending", "{plain}");
}

/// The coordinator's ruling on #599: the definition's profile is part of
/// the chain, so a start naming a connection its starter's profile holds
/// but the agent's own profile does not is refused, the sentence naming
/// the definition's profile, before anything starts or asks its person.
#[tokio::test]
async fn an_explicit_binding_outside_the_definitions_profile_is_refused() {
    let (fundraising, monkeys) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let mut h = super::approval_gate_tests::harness_on_definition_profile(monkeys).await;
    h.service = h.service.with_profiles(Arc::new(TwoProfiles {
        fundraising,
        monkeys,
    }));
    let mut args = h.args("b-1");
    args["contexts"] = json!({ "imap": FUNDRAISING_BINDING });
    let task = keyed_start(&h, fundraising, None, TASK_EXECUTE, args).await;
    assert!(
        matches!(&task, Err(SealSessionError::InvalidArguments(m))
            if *m == crate::domain::execution::contexts_outside_profile("100monkeys")),
        "a connection of the key's profile but not of the agent's own was not refused: {task:?}"
    );
    assert!(h.started().is_empty(), "a run started: {:?}", h.started());
    assert!(h.rows().await.is_empty(), "its person was asked");
}

/// D6 reading R5 within the new rules: a start inside a run on
/// `RUN_PROFILE` that names `BOUND_PROFILE` starts on it, bounded by the
/// run's.
#[tokio::test]
async fn a_start_inside_a_run_naming_another_profile_is_bounded_by_the_run() {
    let mut h = harness().await;
    h.service = h.service.with_profiles(Arc::new(ChainProfiles));
    let token = h.session_for(h.profiled_execution).await;
    let mut args = h.args("b-1");
    args["profile"] = json!(BOUND_PROFILE);
    let pending = h
        .route_tool(&token, TASK_EXECUTE, args, None)
        .await
        .expect("the gated start answers");
    let input = approved_start(&h, pending).await;
    assert_eq!(
        profile_of(&input),
        (
            Some(BOUND_PROFILE.to_string()),
            vec![RUN_PROFILE.to_string()]
        ),
        "a start naming another profile inside a profiled run was not bounded by the run's: \
         {input}"
    );
}

/// `RUN_PROFILE` and `BOUND_PROFILE`, `USER`'s: each lists some tools.
struct ChainProfiles;

/// The tools `RUN_PROFILE` lists, and those `BOUND_PROFILE` lists; their
/// intersection is `aegis.host_state.plan` alone.
const RUN_PROFILE_TOOLS: [&str; 3] = [PLAN, APPLY, TASK_EXECUTE];
const BOUND_PROFILE_TOOLS: [&str; 2] = [PLAN, WORKFLOW_RUN];

#[async_trait]
impl RunProfiles for ChainProfiles {
    async fn contexts_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, ProfileError> {
        self.admission_of(&TenantId::consumer(), person, id).await?;
        Ok(serde_json::Map::new())
    }
    async fn admission_of(
        &self,
        _: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<ProfileAdmission, ProfileError> {
        let tools: &[&str] = match (person, id.to_string().as_str()) {
            (Some(USER), RUN_PROFILE) => &RUN_PROFILE_TOOLS,
            (Some(USER), BOUND_PROFILE) => &BOUND_PROFILE_TOOLS,
            _ => return Err(ProfileError::NotFound),
        };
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

/// No tool outside the intersection is ever admitted: inside a run on
/// `RUN_PROFILE` bounded by `BOUND_PROFILE`, every `aegis` tool of either
/// list, and one of neither, is admitted exactly when both lists name it.
#[tokio::test]
async fn no_tool_outside_the_intersection_is_ever_admitted() {
    let mut h = harness().await;
    h.service = h.service.with_profiles(Arc::new(ChainProfiles));
    let token = h.session_for(h.chained_execution).await;
    let mut wrong = Vec::new();
    for tool in [PLAN, APPLY, TASK_EXECUTE, WORKFLOW_RUN, "aegis.task.list"] {
        let both = RUN_PROFILE_TOOLS.contains(&tool) && BOUND_PROFILE_TOOLS.contains(&tool);
        let args = if tool == TASK_EXECUTE {
            h.args("b-1")
        } else {
            json!({ "name": "web" })
        };
        let answer = h.route_tool(&token, tool, args, None).await;
        if not_in_profile(&answer) == both {
            wrong.push(format!(
                "{tool} (in both: {both}) was {}: {answer:?}",
                if both { "refused" } else { "admitted" }
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// ---------------------------------------------------------------------------
// GET /v1/seal/tools: a key's listing naming a profile in `X-Zaru-Profile`
// lists only the tools both it and the key's own profile admit.
// ---------------------------------------------------------------------------

/// A key on `RUN_PROFILE` listing for `BOUND_PROFILE` is answered only the
/// `aegis` tools both admit; the key's profile alone answers its own.
#[tokio::test]
async fn a_keys_listing_naming_another_profile_lists_the_intersection() {
    let mut h = harness().await;
    h.service = h.service.with_profiles(Arc::new(ChainProfiles));
    let run_profile = uuid::Uuid::parse_str(RUN_PROFILE).unwrap();
    let bound_profile = uuid::Uuid::parse_str(BOUND_PROFILE).unwrap();
    let listed = |narrowed_by: Option<uuid::Uuid>| {
        let h = &h;
        async move {
            let tools = h
                .service
                .get_available_tools_for_person(
                    "gate-test-context",
                    &TenantId::for_consumer_user(USER).unwrap(),
                    USER,
                    None,
                    false,
                    crate::domain::seal_session::AttestingCredential::ApiKey {
                        profile: Some(run_profile),
                    },
                    narrowed_by,
                )
                .await
                .expect("listed");
            let mut names: Vec<String> = tools
                .into_iter()
                .map(|t| t.name)
                .filter(|n| [PLAN, APPLY, TASK_EXECUTE, WORKFLOW_RUN].contains(&n.as_str()))
                .collect();
            names.sort();
            names
        }
    };
    let own = listed(None).await;
    let both = listed(Some(bound_profile)).await;
    assert!(
        own.contains(&PLAN.to_string()) && own.contains(&APPLY.to_string()),
        "the key's own listing lost its profile's tools: {own:?}"
    );
    assert_eq!(
        both,
        vec![PLAN.to_string()],
        "the listing for another profile was not the intersection"
    );
}

/// [`TwoProfiles`], counting every read of a profile's bindings: each
/// `contexts_of`, `admission_of` or `resolution_of` lists its owner's
/// bindings, a statement or more each, a WAN round trip from a member
/// (AEGIS ADR-152).
struct CountedProfiles {
    inner: TwoProfiles,
    reads: std::sync::atomic::AtomicUsize,
}

impl CountedProfiles {
    fn read(&self) {
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[async_trait]
impl RunProfiles for CountedProfiles {
    async fn name_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Option<String> {
        self.inner.name_of(tenant, person, id).await
    }
    async fn contexts_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<serde_json::Map<String, Value>, ProfileError> {
        self.read();
        self.inner.contexts_of(tenant, person, id).await
    }
    async fn admission_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<ProfileAdmission, ProfileError> {
        self.read();
        self.inner.admission_of(tenant, person, id).await
    }
    /// One read, as a store that reads a profile and its owner's bindings
    /// once for both answers.
    async fn resolution_of(
        &self,
        tenant: &TenantId,
        person: Option<&str>,
        id: uuid::Uuid,
    ) -> Result<crate::application::profile_service::ProfileResolution, ProfileError> {
        self.read();
        Ok(crate::application::profile_service::ProfileResolution {
            contexts: self.inner.contexts_of(tenant, person, id).await?,
            admission: self.inner.admission_of(tenant, person, id).await?,
        })
    }
}

/// A call on a key bound to a profile reads that profile once: its
/// connections (for the call's contexts) and its admission (for the tool)
/// come from one read, not one each.
#[tokio::test]
async fn a_keys_profile_is_read_once_per_call() {
    let mut h = harness().await;
    let (fundraising, monkeys) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let counted = Arc::new(CountedProfiles {
        inner: TwoProfiles {
            fundraising,
            monkeys,
        },
        reads: Default::default(),
    });
    h.service = h.service.with_profiles(counted.clone());

    let answer = keyed(&h, Some(fundraising), None, PLAN).await;
    assert!(
        answer.is_ok(),
        "a key on Fundraising, which lists {PLAN}, was refused: {answer:?}"
    );
    assert_eq!(
        counted.reads.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "reads of the key's profile in one call"
    );
}
