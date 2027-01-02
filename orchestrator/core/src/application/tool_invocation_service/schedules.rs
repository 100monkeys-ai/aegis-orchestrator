// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The `aegis.schedule.*` tools (AEGIS ADR-139 N11): a person makes, reads,
//! changes, pauses, resumes, runs now and deletes their schedules, and reads
//! a schedule's runs, through the schedule service the `/v1/schedules` routes
//! use, each tool answering its route's body.
//!
//! `contexts` and `repositories` are reserved dispatch keys, in no
//! model-facing schema: the client writes them from the person's choices,
//! as it does for the starting tools (Zaru ADR-0055 D10). A `create` that
//! carries no `contexts` takes the call's `_meta.contexts` when its session
//! has no execution record (AEGIS ADR-132 S7), so a person's MCP client
//! with chosen contexts schedules with them. No schedule tool is gated:
//! each run's outward calls are (N9).

use super::*;
use crate::application::schedule_service::{
    ScheduleError, ScheduleReader, ScheduleRunView, ScheduleService, ScheduleView,
};
use crate::domain::execution::{ExecutionContexts, ServerChoice};
use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity};
use crate::domain::schedule::{
    ScheduleDraft, ScheduleFire, ScheduleId, SchedulePatch, Timing, OVERLAP_REFUSAL, OWNER_REFUSAL,
    UNAVAILABLE_REFUSAL,
};
use serde_json::json;

/// The schedule tools.
pub(super) const SCHEDULE_TOOLS: [&str; 9] = [
    "aegis.schedule.create",
    "aegis.schedule.list",
    "aegis.schedule.get",
    "aegis.schedule.update",
    "aegis.schedule.pause",
    "aegis.schedule.resume",
    "aegis.schedule.run_now",
    "aegis.schedule.delete",
    "aegis.schedule.runs",
];

/// The refusal of a `limit` out of range, as the runs route answers it.
const LIMIT_REFUSAL: &str = "'limit' must be between 1 and 100.";
/// The refusal of a `schedule_id` that names no schedule of the caller's.
const NOT_FOUND: &str = "Not found";

/// A schedule as `GET /v1/schedules/{id}` answers it.
pub fn schedule_view(view: &ScheduleView) -> Value {
    let s = &view.schedule;
    let (at, recurrence) = match &s.timing {
        Timing::Once { at } => (json!(at), Value::Null),
        Timing::Recurrence(r) => (
            Value::Null,
            json!({
                "cron": r.cron,
                "timezone": r.timezone,
                "jitter_seconds": r.jitter_seconds,
            }),
        ),
    };
    json!({
        "id": s.id.to_string(),
        "tenant_id": s.tenant_id.as_str(),
        "name": s.name,
        "target_kind": s.target_kind.as_str(),
        "target": s.target,
        "version": s.target_version,
        "intent": s.intent,
        "input": s.input,
        "attachments": s.attachments,
        "contexts": s.contexts,
        "profile_id": s.profile_id.map(|p| p.to_string()),
        "profile_bounds": s.profile_bounds.iter().map(|p| p.to_string()).collect::<Vec<_>>(),
        "repositories": s.repositories,
        "at": at,
        "recurrence": recurrence,
        "state": s.state.as_str(),
        "paused_reason": s.paused_reason,
        "suspended": view.suspension.as_ref().map(|suspension| suspension.shown()),
        "next_run_at": view.next_run_at,
        "last_run": view.last_run.as_ref().map(|fire| json!({
            "time": fire.scheduled_time.unwrap_or(fire.fired_at),
            "outcome": fire.outcome.as_str(),
            "execution_id": fire.execution_id.map(|e| e.to_string()),
        })),
        "created_at": s.created_at,
        "updated_at": s.updated_at,
    })
}

fn fire_view(fire: &ScheduleFire) -> Value {
    json!({
        "scheduled_time": fire.scheduled_time,
        "fired_at": fire.fired_at,
        "outcome": fire.outcome.as_str(),
        "execution_id": fire.execution_id.map(|e| e.to_string()),
        "detail": fire.detail,
    })
}

/// One run as `GET /v1/schedules/{id}/runs` answers it.
pub fn schedule_run_view(run: &ScheduleRunView) -> Value {
    let mut view = fire_view(&run.fire);
    view["execution"] = match run.fire.execution_id {
        Some(id) => json!({
            "id": id.to_string(),
            "kind": run.kind.as_str(),
            "status": run.status.as_ref().map(|s| format!("{s:?}").to_lowercase()),
        }),
        None => Value::Null,
    };
    view
}

/// The call's `_meta.contexts`, as the facade parsed it, written back as a
/// `contexts` value: a set of one as its binding id, a larger set as the
/// list, none as `null`.
fn contexts_value(contexts: &ExecutionContexts) -> Value {
    let mut map = serde_json::Map::new();
    for (server, choice) in contexts.servers() {
        let value = match choice {
            ServerChoice::NotGiven => continue,
            ServerChoice::None => Value::Null,
            ServerChoice::Bindings(ids) if ids.len() == 1 => json!(ids[0].0.to_string()),
            ServerChoice::Bindings(ids) => {
                Value::Array(ids.iter().map(|id| json!(id.0.to_string())).collect())
            }
        };
        map.insert(server.to_string(), value);
    }
    Value::Object(map)
}

impl ToolInvocationService {
    fn schedules(&self) -> Result<&Arc<ScheduleService>, String> {
        self.schedule_service
            .as_ref()
            .ok_or_else(|| UNAVAILABLE_REFUSAL.to_string())
    }

    /// Run one `aegis.schedule.*` tool for the call's person.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn invoke_aegis_schedule_tool(
        &self,
        tool_name: &str,
        args: &mut Value,
        execution_id: crate::domain::execution::ExecutionId,
        caller_identity: Option<&UserIdentity>,
        scope: &TenantScope,
        call_contexts: Option<&ExecutionContexts>,
        // The profiles the call carries (AEGIS ADR-140 D7): a run's
        // record's, else the call's `_meta.profile` or its key's. A `create`
        // carries them; one or an `update` naming its own `profile` has it
        // bounded by them; a schedule made or changed inside a profiled run
        // is never wider than the run (ADR-140 Updates, 2026-12-13, D-b
        // revised items 1 (f) and 4 (d)).
        run_chain: &crate::domain::execution::ProfileChain,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        use crate::domain::execution::{PROFILE_BOUNDS_INPUT_KEY, PROFILE_INPUT_KEY};
        let tenant = Self::enforce_tenant_arg(args, scope)?;
        let names_profile = args.get(PROFILE_INPUT_KEY).is_some_and(|p| !p.is_null());
        let names_contexts = args.get("contexts").is_some();
        if !run_chain.is_empty() && args.is_object() {
            let named = args
                .get(PROFILE_INPUT_KEY)
                .and_then(|value| crate::domain::execution::read_profile_value(value).ok());
            match tool_name {
                "aegis.schedule.create" => {
                    // A `profile` that is not one profile id is left for the
                    // schedule's own sentence.
                    if !names_profile || named.is_some() {
                        run_chain.clone().chosen(named).write_into(args);
                    }
                }
                "aegis.schedule.update" if names_profile && named.is_some() => {
                    run_chain.clone().chosen(named).write_into(args);
                }
                "aegis.schedule.update"
                    if args.get(PROFILE_INPUT_KEY).is_some() || names_contexts =>
                {
                    // A schedule's profile left as it is, its new choice
                    // bounded by every profile of the call.
                    args[PROFILE_BOUNDS_INPUT_KEY] = json!(run_chain
                        .all()
                        .iter()
                        .map(|profile| profile.to_string())
                        .collect::<Vec<_>>());
                }
                _ => {}
            }
        }
        if tool_name == "aegis.schedule.create"
            && run_chain.is_empty()
            && !names_contexts
            && !names_profile
        {
            if let Some(contexts) = call_contexts {
                // S7: a session whose execution has a record ignores the
                // call's `_meta.contexts`.
                // A record that cannot be read refuses the call (ITEM-316).
                let has_record = self.execution_record(execution_id).await?.is_some();
                if !has_record {
                    args["contexts"] = contexts_value(contexts);
                }
            }
        }
        let answer = self
            .schedule_tool_answer(
                tool_name,
                args,
                caller_identity,
                &tenant,
                scope.key_scopes.as_ref(),
            )
            .await;
        Ok(ToolInvocationResult::Direct(match answer {
            Ok(body) => body,
            Err(sentence) => json!({ "tool": tool_name, "error": sentence }),
        }))
    }

    async fn schedule_tool_answer(
        &self,
        tool_name: &str,
        args: &Value,
        caller_identity: Option<&UserIdentity>,
        tenant: &TenantId,
        // The scopes of the key behind the call, which the schedule's runs
        // carry (aa ITEM-417).
        key_scopes: Option<&Vec<String>>,
    ) -> Result<Value, String> {
        let service = self.schedules()?;
        match tool_name {
            "aegis.schedule.create" => {
                let owner = person(caller_identity)?;
                let mut draft: ScheduleDraft = arguments(tool_name, args)?;
                draft.key_scopes = key_scopes.cloned();
                let view = service
                    .create(owner, tenant, draft)
                    .await
                    .map_err(sentence)?;
                Ok(json!({ "schedule": schedule_view(&view) }))
            }
            "aegis.schedule.list" => {
                let reader = reader(caller_identity, tenant)?;
                let views = service.list(&reader).await.map_err(sentence)?;
                Ok(json!({
                    "count": views.len(),
                    "schedules": views.iter().map(schedule_view).collect::<Vec<_>>(),
                }))
            }
            "aegis.schedule.get" => {
                let reader = reader(caller_identity, tenant)?;
                let view = service
                    .get(&reader, schedule_id(args)?)
                    .await
                    .map_err(sentence)?;
                Ok(json!({ "schedule": schedule_view(&view) }))
            }
            "aegis.schedule.update" => {
                let owner = person(caller_identity)?;
                let id = schedule_id(args)?;
                let mut patch: SchedulePatch = arguments(tool_name, args)?;
                patch.key_scopes = key_scopes.cloned();
                // Written by `say_started_from`, never by the caller.
                patch.started_from = args
                    .get(crate::domain::execution::STARTED_FROM_INPUT_KEY)
                    .cloned();
                let view = service.update(owner, id, patch).await.map_err(sentence)?;
                Ok(json!({ "schedule": schedule_view(&view) }))
            }
            "aegis.schedule.pause" => {
                let owner = person(caller_identity)?;
                let view = service
                    .pause(owner, schedule_id(args)?)
                    .await
                    .map_err(sentence)?;
                Ok(json!({ "schedule": schedule_view(&view) }))
            }
            "aegis.schedule.resume" => {
                let owner = person(caller_identity)?;
                let view = service
                    .resume(owner, schedule_id(args)?)
                    .await
                    .map_err(sentence)?;
                Ok(json!({ "schedule": schedule_view(&view) }))
            }
            "aegis.schedule.run_now" => {
                let owner = person(caller_identity)?;
                let run = service
                    .run_now(owner, schedule_id(args)?, key_scopes.cloned())
                    .await
                    .map_err(sentence)?;
                Ok(json!({ "run": schedule_run_view(&run) }))
            }
            "aegis.schedule.delete" => {
                let owner = person(caller_identity)?;
                let id = schedule_id(args)?;
                service.delete(owner, id).await.map_err(sentence)?;
                Ok(json!({ "deleted": id.to_string() }))
            }
            "aegis.schedule.runs" => {
                let reader = reader(caller_identity, tenant)?;
                let id = schedule_id(args)?;
                let limit = match args.get("limit") {
                    None | Some(Value::Null) => 20,
                    Some(value) => value
                        .as_i64()
                        .filter(|n| (1..=100).contains(n))
                        .ok_or_else(|| LIMIT_REFUSAL.to_string())?,
                };
                let runs = service
                    .runs(&reader, id, limit as usize)
                    .await
                    .map_err(sentence)?;
                Ok(json!({
                    "count": runs.len(),
                    "runs": runs.iter().map(schedule_run_view).collect::<Vec<_>>(),
                }))
            }
            other => Err(format!("Unknown schedule tool '{other}'")),
        }
    }
}

/// The sentence a refusal of the service is answered with, as its route
/// words it.
fn sentence(e: ScheduleError) -> String {
    match e {
        ScheduleError::Refused(sentence) | ScheduleError::Forbidden(sentence) => sentence,
        ScheduleError::NotFound => NOT_FOUND.to_string(),
        ScheduleError::Unavailable => UNAVAILABLE_REFUSAL.to_string(),
        ScheduleError::Overlap => OVERLAP_REFUSAL.to_string(),
        ScheduleError::Archived(target) => target.to_string(),
        ScheduleError::Repository(detail) => {
            tracing::error!(error = %detail, "Schedule store failed");
            "Schedule store failed".to_string()
        }
    }
}

/// The person a change is made for; anyone else is refused (N3).
fn person(identity: Option<&UserIdentity>) -> Result<&UserIdentity, String> {
    match identity {
        Some(identity)
            if matches!(
                identity.identity_kind,
                IdentityKind::ConsumerUser { .. } | IdentityKind::TenantUser { .. }
            ) =>
        {
            Ok(identity)
        }
        _ => Err(OWNER_REFUSAL.to_string()),
    }
}

/// Who reads: the owner, or an operator reading the call's tenant.
fn reader(identity: Option<&UserIdentity>, tenant: &TenantId) -> Result<ScheduleReader, String> {
    match identity.map(|i| (&i.identity_kind, i)) {
        Some((IdentityKind::ConsumerUser { .. } | IdentityKind::TenantUser { .. }, identity)) => {
            Ok(ScheduleReader::Owner {
                sub: identity.sub.clone(),
            })
        }
        Some((IdentityKind::Operator { .. }, _)) => Ok(ScheduleReader::Operator {
            tenant: tenant.clone(),
        }),
        _ => Err(OWNER_REFUSAL.to_string()),
    }
}

fn schedule_id(args: &Value) -> Result<ScheduleId, String> {
    args.get("schedule_id")
        .and_then(Value::as_str)
        .and_then(ScheduleId::parse)
        .ok_or_else(|| NOT_FOUND.to_string())
}

/// The call's arguments read as the route reads its body.
fn arguments<T: serde::de::DeserializeOwned>(tool_name: &str, args: &Value) -> Result<T, String> {
    serde_json::from_value(args.clone()).map_err(|e| format!("{tool_name} arguments: {e}"))
}

#[cfg(test)]
mod tests {
    use super::super::approval_gate_tests::{harness, Harness, BOUND_PROFILE, RUN_PROFILE, USER};
    use super::*;
    use crate::application::ports::{
        ScheduleEnginePort, TemporalScheduleDescription, TemporalScheduleSpec,
    };
    use crate::application::schedule_service::ScheduledRunPort;
    use crate::domain::execution::{ExecutionId, ExecutionStatus};
    use crate::domain::schedule::{Schedule, TargetKind, OVERLAP_REFUSAL, TIMING_REFUSAL};
    use crate::infrastructure::repositories::postgres_schedule::InMemoryScheduleRepository;
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;

    const BINDING: &str = "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";
    const OTHER_BINDING: &str = "5a6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";

    /// Temporal's schedules, held as given.
    #[derive(Default)]
    struct HeldSchedules(StdMutex<HashMap<String, TemporalScheduleSpec>>);

    #[async_trait::async_trait]
    impl ScheduleEnginePort for HeldSchedules {
        async fn create_schedule(&self, spec: &TemporalScheduleSpec) -> anyhow::Result<()> {
            self.0
                .lock()
                .unwrap()
                .insert(spec.temporal_schedule_id.clone(), spec.clone());
            Ok(())
        }
        async fn update_schedule(&self, spec: &TemporalScheduleSpec) -> anyhow::Result<()> {
            self.create_schedule(spec).await
        }
        async fn set_schedule_paused(&self, id: &str, paused: bool) -> anyhow::Result<()> {
            if let Some(spec) = self.0.lock().unwrap().get_mut(id) {
                spec.paused = paused;
            }
            Ok(())
        }
        async fn delete_schedule(&self, id: &str) -> anyhow::Result<()> {
            self.0.lock().unwrap().remove(id);
            Ok(())
        }
        async fn describe_schedule(
            &self,
            id: &str,
        ) -> anyhow::Result<Option<TemporalScheduleDescription>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(id)
                .map(|spec| TemporalScheduleDescription {
                    paused: spec.paused,
                    next_action_times: vec![chrono::DateTime::parse_from_rfc3339(
                        "2026-10-09T15:00:00Z",
                    )
                    .unwrap()
                    .with_timezone(&chrono::Utc)],
                }))
        }
    }

    /// Starts nothing: no tool here fires a schedule.
    struct NoRuns;

    #[async_trait::async_trait]
    impl ScheduledRunPort for NoRuns {
        async fn start(&self, _: &Schedule, _: &UserIdentity) -> Result<ExecutionId, String> {
            Err("not exercised".into())
        }
        async fn run_status(
            &self,
            _: TargetKind,
            _: &TenantId,
            _: ExecutionId,
        ) -> anyhow::Result<Option<ExecutionStatus>> {
            Ok(None)
        }
    }

    /// The gate harness with a schedule service over the in-memory store.
    async fn with_schedules() -> (Harness, Arc<ScheduleService>) {
        let mut h = harness().await;
        let schedules = Arc::new(ScheduleService::new(
            Arc::new(InMemoryScheduleRepository::new()),
            Arc::new(HeldSchedules::default()),
            Arc::new(NoRuns),
        ));
        h.service = h.service.with_schedule_service(schedules.clone());
        (h, schedules)
    }

    /// Starts every run it is asked to; each reads `Running` while
    /// `running` is set, else `Completed`.
    #[derive(Default)]
    struct StartingRuns(StdMutex<Vec<String>>, std::sync::atomic::AtomicBool);

    #[async_trait::async_trait]
    impl ScheduledRunPort for StartingRuns {
        async fn start(&self, _: &Schedule, owner: &UserIdentity) -> Result<ExecutionId, String> {
            self.0.lock().unwrap().push(owner.sub.clone());
            Ok(ExecutionId::new())
        }
        async fn run_status(
            &self,
            _: TargetKind,
            _: &TenantId,
            _: ExecutionId,
        ) -> anyhow::Result<Option<ExecutionStatus>> {
            Ok(Some(if self.1.load(std::sync::atomic::Ordering::SeqCst) {
                ExecutionStatus::Running
            } else {
                ExecutionStatus::Completed
            }))
        }
    }

    fn draft(extra: Value) -> Value {
        let mut draft = json!({
            "name": "Weekday triage",
            "target_kind": "agent",
            "target": "mail-triage",
            "intent": "triage my inbox",
            "recurrence": { "cron": "0 15 * * 1-5", "timezone": "Europe/Berlin" },
        });
        for (key, value) in extra.as_object().unwrap() {
            draft[key] = value.clone();
        }
        draft
    }

    async fn stored(schedules: &ScheduleService, id: &str) -> Schedule {
        schedules
            .get(
                &ScheduleReader::Owner { sub: USER.into() },
                ScheduleId::parse(id).unwrap(),
            )
            .await
            .expect("the schedule is stored")
            .schedule
    }

    /// N11: each of the eight tools does what its route does, for the call's
    /// person, and answers the route's body.
    #[tokio::test]
    async fn the_eight_tools_make_read_change_pause_resume_and_delete_a_schedule() {
        let (h, schedules) = with_schedules().await;
        let token = h.session_for(ExecutionId::new()).await;
        let call = |tool: &'static str, args: Value| {
            let h = &h;
            let token = token.clone();
            async move {
                h.route_tool(&token, tool, args, None)
                    .await
                    .unwrap_or_else(|e| json!({ "refused": e.to_string() }))
            }
        };

        let made = call("aegis.schedule.create", draft(json!({}))).await;
        let id = made["schedule"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let view = |tool: &str, body: &Value| {
            (
                tool.to_string(),
                body["schedule"]["name"].clone(),
                body["schedule"]["state"].clone(),
                body["schedule"]["next_run_at"].clone(),
            )
        };
        let next = json!("2026-10-09T15:00:00Z");
        let mut answered = vec![view("create", &made)];
        let listed = call("aegis.schedule.list", json!({})).await;
        answered.push((
            "list".into(),
            listed["count"].clone(),
            listed["schedules"][0]["id"].clone(),
            Value::Null,
        ));
        answered.push(view(
            "get",
            &call("aegis.schedule.get", json!({ "schedule_id": id })).await,
        ));
        answered.push(view(
            "update",
            &call(
                "aegis.schedule.update",
                json!({ "schedule_id": id, "name": "Weekday triage, late" }),
            )
            .await,
        ));
        answered.push(view(
            "pause",
            &call("aegis.schedule.pause", json!({ "schedule_id": id })).await,
        ));
        answered.push(view(
            "resume",
            &call("aegis.schedule.resume", json!({ "schedule_id": id })).await,
        ));
        let runs = call("aegis.schedule.runs", json!({ "schedule_id": id })).await;
        answered.push((
            "runs".into(),
            runs["count"].clone(),
            runs["runs"].clone(),
            Value::Null,
        ));
        let deleted = call("aegis.schedule.delete", json!({ "schedule_id": id })).await;
        answered.push((
            "delete".into(),
            deleted["deleted"].clone(),
            Value::Null,
            Value::Null,
        ));
        let after = call("aegis.schedule.list", json!({})).await;
        answered.push((
            "list".into(),
            after["count"].clone(),
            Value::Null,
            Value::Null,
        ));

        assert_eq!(
            answered,
            vec![
                (
                    "create".into(),
                    json!("Weekday triage"),
                    json!("active"),
                    next.clone()
                ),
                ("list".into(), json!(1), json!(id), Value::Null),
                (
                    "get".into(),
                    json!("Weekday triage"),
                    json!("active"),
                    next.clone()
                ),
                (
                    "update".into(),
                    json!("Weekday triage, late"),
                    json!("active"),
                    next.clone()
                ),
                (
                    "pause".into(),
                    json!("Weekday triage, late"),
                    json!("paused"),
                    Value::Null
                ),
                (
                    "resume".into(),
                    json!("Weekday triage, late"),
                    json!("active"),
                    next.clone()
                ),
                ("runs".into(), json!(0), json!([]), Value::Null),
                ("delete".into(), json!(id), Value::Null, Value::Null),
                ("list".into(), json!(0), Value::Null, Value::Null),
            ],
            "the schedule tools did not each do and answer what their routes do"
        );
        let _ = schedules;
    }

    /// N11: `contexts` and `repositories` are kept from the call; a `create`
    /// with no `contexts` takes the call's `_meta.contexts` when its session
    /// has no execution record, and none when it has one (S7).
    #[tokio::test]
    async fn contexts_come_from_the_call_else_from_meta_contexts_on_a_session_with_no_record() {
        let (h, schedules) = with_schedules().await;
        let conversation = h.session_for(ExecutionId::new()).await;
        let agent_run = h.session_for(h.execution).await;
        let meta = Some(json!({ "contexts": { "imap": BINDING } }));
        let repositories = json!([{ "binding_id": OTHER_BINDING }]);

        let mut stored_contexts = Vec::new();
        for (token, args) in [
            (&conversation, draft(json!({}))),
            (
                &conversation,
                draft(
                    json!({ "contexts": { "imap": OTHER_BINDING }, "repositories": repositories }),
                ),
            ),
            (&agent_run, draft(json!({}))),
        ] {
            let made = h
                .route_tool(token, "aegis.schedule.create", args, meta.clone())
                .await
                .expect("create answers");
            let id = made["schedule"]["id"]
                .as_str()
                .unwrap_or_else(|| panic!("no schedule made: {made}"));
            let schedule = stored(&schedules, id).await;
            stored_contexts.push((schedule.contexts, schedule.repositories));
        }
        assert_eq!(
            stored_contexts,
            vec![
                (Some(json!({ "imap": BINDING })), None),
                (
                    Some(json!({ "imap": OTHER_BINDING })),
                    Some(repositories.clone())
                ),
                (None, None),
            ],
            "a schedule's contexts were not the call's, else its _meta.contexts on a session \
             with no record"
        );
    }

    /// A schedule made or changed inside a run names only connections that
    /// run chose (Zaru ADR-0071 D3): naming another is refused, and nothing
    /// is made or changed. A person's own call names any of theirs.
    #[tokio::test]
    async fn a_schedule_made_or_changed_in_a_run_names_only_connections_the_run_chose() {
        let (h, schedules) = with_schedules().await;
        let conversation = h.session_for(ExecutionId::new()).await;
        let agent_run = h.session_for(h.execution).await;
        let contexts = json!({ "imap": BINDING });
        let made = h
            .route_tool(
                &conversation,
                "aegis.schedule.create",
                draft(json!({ "contexts": contexts })),
                None,
            )
            .await
            .expect("a person's own create answers");
        let id = made["schedule"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no schedule made: {made}"))
            .to_string();

        let other = json!({ "imap": OTHER_BINDING });
        let sentence = crate::application::execution::child_widens_sentence("imap");
        for (tool, args) in [
            (
                "aegis.schedule.create",
                draft(json!({ "name": "Another", "contexts": other })),
            ),
            (
                "aegis.schedule.create",
                draft(json!({ "name": "Another", "input": { "contexts": other } })),
            ),
            (
                "aegis.schedule.update",
                json!({ "schedule_id": id, "contexts": other }),
            ),
        ] {
            let refused = h.route_tool(&agent_run, tool, args.clone(), None).await;
            assert!(
                matches!(&refused, Err(SealSessionError::InvalidArguments(m)) if *m == sentence),
                "{tool} {args} in a run that chose nothing was not refused: {refused:?}"
            );
        }
        let listed = h
            .route_tool(&conversation, "aegis.schedule.list", json!({}), None)
            .await
            .expect("list answers");
        assert_eq!(listed["count"], json!(1), "a refused create made one");
        assert_eq!(
            stored(&schedules, &id).await.contexts,
            Some(contexts),
            "the refused update changed the schedule"
        );
    }

    /// Every profile, its list naming `aegis.schedule.create` and
    /// `aegis.schedule.update`.
    struct RunProfile;

    #[async_trait::async_trait]
    impl crate::application::profile_service::RunProfiles for RunProfile {
        async fn name_of(&self, _: &TenantId, _: Option<&str>, _: uuid::Uuid) -> Option<String> {
            Some("Run".to_string())
        }
        async fn contexts_of(
            &self,
            _: &TenantId,
            _: Option<&str>,
            _: uuid::Uuid,
        ) -> Result<serde_json::Map<String, Value>, crate::application::profile_service::ProfileError>
        {
            Ok(json!({ "imap": [BINDING] }).as_object().unwrap().clone())
        }
        async fn admission_of(
            &self,
            _: &TenantId,
            _: Option<&str>,
            _: uuid::Uuid,
        ) -> Result<
            crate::application::profile_service::ProfileAdmission,
            crate::application::profile_service::ProfileError,
        > {
            Ok(crate::application::profile_service::ProfileAdmission {
                tools: crate::domain::profile::ToolAllowList(
                    ["aegis.schedule.create", "aegis.schedule.update"]
                        .iter()
                        .map(|t| crate::domain::profile::ToolPattern::parse(t).unwrap())
                        .collect(),
                ),
                families: vec![],
            })
        }
    }

    /// The schedules harness on [`RunProfile`], its schedule service
    /// reading the same profiles.
    async fn in_a_profiled_run() -> (Harness, Arc<ScheduleService>) {
        let mut h = harness().await;
        let schedules = Arc::new(
            ScheduleService::new(
                Arc::new(InMemoryScheduleRepository::new()),
                Arc::new(HeldSchedules::default()),
                Arc::new(NoRuns),
            )
            .with_profiles(Arc::new(RunProfile)),
        );
        h.service = h
            .service
            .with_schedule_service(schedules.clone())
            .with_profiles(Arc::new(RunProfile));
        (h, schedules)
    }

    /// Inside a run on a profile, `aegis.schedule.update` or `create`
    /// naming another profile stores it bounded by the run's (ADR-140
    /// Updates, 2026-12-13, D-b revised item 4 (d)): never wider than the
    /// run.
    #[tokio::test]
    async fn a_schedule_naming_another_profile_in_a_profiled_run_is_bounded_by_it() {
        let (h, schedules) = in_a_profiled_run().await;
        let run = h.session_for(h.profiled_execution).await;
        let run_profile = uuid::Uuid::parse_str(RUN_PROFILE).unwrap();
        let other = uuid::Uuid::new_v4();
        let made = h
            .route_tool(&run, "aegis.schedule.create", draft(json!({})), None)
            .await
            .expect("create answers");
        let id = made["schedule"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no schedule made: {made}"))
            .to_string();

        let updated = h
            .route_tool(
                &run,
                "aegis.schedule.update",
                json!({ "schedule_id": id, "profile": other.to_string() }),
                None,
            )
            .await
            .expect("update answers");
        assert!(updated.get("error").is_none(), "{updated}");
        let stored_update = stored(&schedules, &id).await;
        assert_eq!(
            (stored_update.profile_id, stored_update.profile_bounds),
            (Some(other), vec![run_profile]),
            "an update naming another profile in a profiled run was not bounded by the run's"
        );

        let created = h
            .route_tool(
                &run,
                "aegis.schedule.create",
                draft(json!({ "name": "Another", "profile": other.to_string() })),
                None,
            )
            .await
            .expect("create answers");
        let created_id = created["schedule"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no schedule made: {created}"));
        let stored_create = stored(&schedules, created_id).await;
        assert_eq!(
            (stored_create.profile_id, stored_create.profile_bounds),
            (Some(other), vec![run_profile]),
            "a create naming another profile in a profiled run was not bounded by the run's"
        );
    }

    /// Inside a run on a profile, `aegis.schedule.create` or `update`
    /// naming a connection its profile does not hold is refused with the
    /// profile named, and the schedule is unchanged; a subset of its
    /// profile's connections is stored beside the profile (ADR-140 D10,
    /// relaxed).
    #[tokio::test]
    async fn a_schedule_names_only_its_profiles_connections() {
        let (h, schedules) = in_a_profiled_run().await;
        let run = h.session_for(h.profiled_execution).await;
        let run_profile = uuid::Uuid::parse_str(RUN_PROFILE).unwrap();
        let made = h
            .route_tool(&run, "aegis.schedule.create", draft(json!({})), None)
            .await
            .expect("create answers");
        let id = made["schedule"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no schedule made: {made}"))
            .to_string();
        let sentence = crate::domain::execution::contexts_outside_profile("Run");
        let outside = json!({ "imap": OTHER_BINDING });

        let updated = h
            .route_tool(
                &run,
                "aegis.schedule.update",
                json!({ "schedule_id": id, "contexts": outside }),
                None,
            )
            .await
            .expect("update answers");
        assert_eq!(updated["error"], json!(sentence), "{updated}");
        let created = h
            .route_tool(
                &run,
                "aegis.schedule.create",
                draft(json!({ "name": "Another", "contexts": outside })),
                None,
            )
            .await
            .expect("create answers");
        assert_eq!(created["error"], json!(sentence), "{created}");
        let unchanged = stored(&schedules, &id).await;
        assert_eq!(
            (unchanged.profile_id, unchanged.contexts),
            (Some(run_profile), None),
            "the refused update changed the schedule"
        );

        let subset = h
            .route_tool(
                &run,
                "aegis.schedule.update",
                json!({ "schedule_id": id, "contexts": { "imap": BINDING } }),
                None,
            )
            .await
            .expect("update answers");
        assert!(subset.get("error").is_none(), "{subset}");
        let narrowed = stored(&schedules, &id).await;
        assert_eq!(
            (narrowed.profile_id, narrowed.contexts),
            (Some(run_profile), Some(json!({ "imap": BINDING }))),
            "a subset of the profile's connections was not stored beside it"
        );
    }

    /// A schedule created inside a run on two profiles carries both: the
    /// run's profile, bounded by the run's bounds; its fire starts on both.
    #[tokio::test]
    async fn a_schedule_created_in_a_run_on_two_profiles_fires_on_both() {
        let (h, schedules) = in_a_profiled_run().await;
        let run = h.session_for(h.chained_execution).await;
        let made = h
            .route_tool(&run, "aegis.schedule.create", draft(json!({})), None)
            .await
            .expect("create answers");
        let id = made["schedule"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no schedule made: {made}"));
        let schedule = stored(&schedules, id).await;
        let input = schedule.start_input();
        assert_eq!(
            (input.get("profile"), input.get("profile_bounds")),
            (Some(&json!(RUN_PROFILE)), Some(&json!([BOUND_PROFILE]))),
            "the schedule's fire did not carry both profiles: {input}"
        );
    }

    /// ADR-140 Updates, 2026-12-13, D-b revised item 1 (f): a schedule
    /// created inside a run on a profile, naming neither `profile` nor
    /// `contexts`, starts its runs on the run's profile.
    #[tokio::test]
    async fn a_schedule_created_in_a_profiled_run_inherits_the_runs_profile() {
        let (h, schedules) = in_a_profiled_run().await;
        let run = h.session_for(h.profiled_execution).await;
        let made = h
            .route_tool(&run, "aegis.schedule.create", draft(json!({})), None)
            .await
            .expect("create answers");
        let id = made["schedule"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no schedule made: {made}"));
        assert_eq!(
            stored(&schedules, id).await.profile_id,
            Some(uuid::Uuid::parse_str(RUN_PROFILE).unwrap()),
            "a schedule created in a profiled run did not inherit the run's profile"
        );
    }

    /// AEGIS ADR-164 (zaru Q-127): a schedule made or changed from a run that
    /// does not say who chose its input does not say it either, and a later
    /// change by its person leaves that as it is.
    #[tokio::test]
    async fn a_schedule_from_a_run_says_no_more_of_who_chose_its_input() {
        use super::super::run_input_tests::with_step_run;
        for by_hand in [false, true] {
            let (h, schedules) = with_schedules().await;
            let h = with_step_run(h, by_hand).await;
            let run = h.session_for(h.step_execution).await;
            let person = h.session_for(ExecutionId::new()).await;
            let mut ids = Vec::new();
            for token in [&run, &person] {
                let made = h
                    .route_tool(token, "aegis.schedule.create", draft(json!({})), None)
                    .await
                    .expect("create answers");
                ids.push(
                    made["schedule"]["id"]
                        .as_str()
                        .unwrap_or_else(|| panic!("no schedule made: {made}"))
                        .to_string(),
                );
            }
            let unknown = |schedule: Schedule| schedule.input_chooser_unknown;
            assert_eq!(unknown(stored(&schedules, &ids[0]).await), by_hand);
            assert!(
                !unknown(stored(&schedules, &ids[1]).await),
                "a person's own"
            );
            for token in [&run, &person] {
                h.route_tool(
                    token,
                    "aegis.schedule.update",
                    json!({ "schedule_id": ids[1], "input": { "folder": "inbox" } }),
                    None,
                )
                .await
                .expect("update answers");
                assert_eq!(unknown(stored(&schedules, &ids[1]).await), by_hand);
            }
        }
    }

    /// A schedule made from a run on a lane, or given its input from one, is
    /// told of that lane, and so is each run it starts.
    #[tokio::test]
    async fn a_schedule_from_a_run_on_a_lane_is_told_of_the_lane() {
        use super::super::run_input_tests::with_run_of;
        use crate::domain::execution::STARTED_FROM_INPUT_KEY;
        let (h, schedules) = with_schedules().await;
        let on_a_lane = json!({ "carbon_pipeline": { "lane": "feat/x" } });
        let h = with_run_of(h, on_a_lane).await;
        let run = h.session_for(h.step_execution).await;
        let person = h.session_for(ExecutionId::new()).await;
        let mut ids = Vec::new();
        for token in [&run, &person] {
            let made = h
                .route_tool(token, "aegis.schedule.create", draft(json!({})), None)
                .await
                .expect("create answers");
            let id = made["schedule"]["id"].as_str();
            ids.push(id.unwrap_or_else(|| panic!("{made}")).to_string());
        }
        let lane =
            |schedule: Schedule| schedule.start_input()[STARTED_FROM_INPUT_KEY]["lane"].clone();
        assert_eq!(lane(stored(&schedules, &ids[0]).await), "feat/x");
        assert_eq!(lane(stored(&schedules, &ids[1]).await), Value::Null);
        let args = json!({ "schedule_id": ids[1], "input": { "folder": "inbox" } });
        h.route_tool(&run, "aegis.schedule.update", args, None)
            .await
            .expect("update answers");
        let changed = stored(&schedules, &ids[1]).await;
        assert_eq!(changed.input["folder"], "inbox");
        assert_eq!(lane(changed), "feat/x");
    }

    /// A schedule whose input says that a proposed run made it starts its runs
    /// held as that run is. A later change from a run on a lane, or by its
    /// person, of something else leaves that so.
    #[tokio::test]
    async fn a_schedule_held_as_a_proposed_run_stays_so() {
        use super::super::run_input_tests::with_run_of;
        use crate::domain::execution::STARTED_FROM_INPUT_KEY;
        use crate::domain::proposed_run::is_proposed;
        let (h, schedules) = with_schedules().await;
        let person = h.session_for(ExecutionId::new()).await;
        let marked = json!({ "folder": "inbox", STARTED_FROM_INPUT_KEY: { "as": "proposed" } });
        let given = draft(json!({ "input": marked }));
        let made = h
            .route_tool(&person, "aegis.schedule.create", given, None)
            .await
            .expect("create answers");
        let id = made["schedule"]["id"].as_str();
        let id = id.unwrap_or_else(|| panic!("{made}")).to_string();
        let input = stored(&schedules, &id).await.start_input();
        assert!(is_proposed(&input), "{input}");
        assert_eq!(input["folder"], "inbox", "{input}");

        let on_a_lane = json!({ "carbon_pipeline": { "lane": "feat/x" } });
        let h = with_run_of(h, on_a_lane).await;
        let run = h.session_for(h.step_execution).await;
        for (token, name) in [(&run, "From a lane"), (&person, "By its person")] {
            let args = json!({ "schedule_id": id, "name": name });
            let changed = h
                .route_tool(token, "aegis.schedule.update", args, None)
                .await
                .expect("update answers");
            assert_eq!(changed["schedule"]["name"], name, "{changed}");
            let input = stored(&schedules, &id).await.start_input();
            assert!(is_proposed(&input), "{name}: {input}");
        }
    }

    /// A schedule that a run on a lane changes carries that run's own mark,
    /// whatever the input it sends says of where it comes from. One held as a
    /// proposed or a shadow run stays held as that.
    #[tokio::test]
    async fn a_schedule_changed_from_a_run_carries_that_runs_own_mark() {
        use super::super::approval_gate_tests::STEP_RUN;
        use super::super::run_input_tests::with_run_of;
        use crate::domain::execution::STARTED_FROM_INPUT_KEY;
        let another = uuid::Uuid::new_v4().to_string();
        let on_a_lane = json!({ "carbon_pipeline": { "lane": "feat/x" } });
        for (made_with, held_as) in [
            (json!({}), "lane"),
            (
                json!({ "carbon_pipeline": { "proposed": true } }),
                "proposed",
            ),
            (
                json!({ STARTED_FROM_INPUT_KEY: { "as": "shadow" } }),
                "shadow",
            ),
        ] {
            for sent in [
                json!({ "folder": "inbox" }),
                json!({ "carbon_pipeline": { "proposed": true } }),
                json!({ STARTED_FROM_INPUT_KEY: { "as": "proposed", "run": another } }),
                json!({ STARTED_FROM_INPUT_KEY: { "as": "lane", "run": another } }),
            ] {
                let case = format!("{held_as} {sent}");
                let (h, schedules) = with_schedules().await;
                let person = h.session_for(ExecutionId::new()).await;
                let given = draft(json!({ "input": made_with }));
                let made = h
                    .route_tool(&person, "aegis.schedule.create", given, None)
                    .await
                    .expect("create answers");
                let id = made["schedule"]["id"].as_str();
                let id = id.unwrap_or_else(|| panic!("{made}")).to_string();

                let h = with_run_of(h, on_a_lane.clone()).await;
                let run = h.session_for(h.step_execution).await;
                let args = json!({ "schedule_id": id, "input": sent });
                h.route_tool(&run, "aegis.schedule.update", args, None)
                    .await
                    .expect("update answers");
                let input = stored(&schedules, &id).await.start_input();
                let mark = &input[STARTED_FROM_INPUT_KEY];
                assert_eq!(mark["as"], held_as, "{case}: {input}");
                assert_eq!(mark["run"], STEP_RUN.to_string(), "{case}: {input}");
            }
        }
    }

    /// An agent of a proposed or a shadow run makes no schedule, and changes,
    /// runs, pauses, resumes and deletes none of its person's. An agent of the
    /// trunk's run does.
    #[tokio::test]
    async fn a_proposed_or_a_shadow_run_leaves_its_persons_schedules_as_they_are() {
        use super::super::run_input_tests::with_run_of;
        use crate::domain::execution::STARTED_FROM_INPUT_KEY;
        let mut h = harness().await;
        let runs = Arc::new(StartingRuns::default());
        let schedules = Arc::new(ScheduleService::new(
            Arc::new(InMemoryScheduleRepository::new()),
            Arc::new(HeldSchedules::default()),
            runs.clone(),
        ));
        h.service = h.service.with_schedule_service(schedules.clone());
        let person = h.session_for(ExecutionId::new()).await;
        let mut ids = Vec::new();
        for name in ["Active", "Paused"] {
            let given = draft(json!({ "name": name }));
            let made = h
                .route_tool(&person, "aegis.schedule.create", given, None)
                .await
                .expect("create answers");
            let id = made["schedule"]["id"].as_str();
            ids.push(id.unwrap_or_else(|| panic!("{made}")).to_string());
        }
        let args = json!({ "schedule_id": ids[1] });
        h.route_tool(&person, "aegis.schedule.pause", args, None)
            .await
            .expect("pause answers");

        for held in [
            json!({ "carbon_pipeline": { "proposed": true } }),
            json!({ STARTED_FROM_INPUT_KEY: { "as": "shadow" } }),
        ] {
            let case = held.to_string();
            h = with_run_of(h, held).await;
            for id in &ids {
                let before = stored(&schedules, id).await;
                let weekly = json!({ "recurrence": { "cron": "0 9 * * 1" } });
                for (tool, sent) in [
                    ("aegis.schedule.update", json!({ "name": "Another" })),
                    ("aegis.schedule.update", weekly),
                    ("aegis.schedule.create", draft(json!({}))),
                    ("aegis.schedule.run_now", json!({})),
                    ("aegis.schedule.pause", json!({})),
                    ("aegis.schedule.resume", json!({})),
                    ("aegis.schedule.delete", json!({})),
                ] {
                    let mut args = sent;
                    args["schedule_id"] = json!(id);
                    match h.call_as(h.step_execution, tool, args).await {
                        Err(e) => {
                            let refused = format!("{tool} is refused: ");
                            assert!(e.to_string().contains(&refused), "{case}: {e}");
                        }
                        Ok(answer) => panic!("{case} {tool} answered {answer:?}"),
                    }
                    assert_eq!(stored(&schedules, id).await, before, "{case} {tool}");
                }
            }
            assert!(runs.0.lock().unwrap().is_empty(), "{case}");
            let reader = ScheduleReader::Owner { sub: USER.into() };
            let kept = schedules.list(&reader).await.expect("the list is read");
            assert_eq!(kept.len(), ids.len(), "{case}");
        }

        let h = with_run_of(h, json!({})).await;
        let run = h.session_for(h.step_execution).await;
        let renamed = json!({ "schedule_id": ids[0], "name": "Another" });
        for (tool, args) in [
            ("aegis.schedule.update", renamed),
            ("aegis.schedule.create", draft(json!({ "name": "Third" }))),
        ] {
            let answer = h.route_tool(&run, tool, args, None).await;
            let answer = answer.expect("the trunk's run is answered");
            assert!(answer.get("error").is_none(), "{tool}: {answer}");
        }
        for tool in [
            "aegis.schedule.pause",
            "aegis.schedule.resume",
            "aegis.schedule.run_now",
            "aegis.schedule.delete",
        ] {
            let args = json!({ "schedule_id": ids[0] });
            let answer = h.route_tool(&run, tool, args, None).await;
            let answer = answer.expect("the trunk's run is answered");
            assert!(answer.get("error").is_none(), "{tool}: {answer}");
        }
        assert_eq!(runs.0.lock().unwrap().len(), 1);
    }

    /// An agent of a proposed or a shadow run reads none of its person's
    /// schedules, and its refusal shows nothing of them. An agent of a lane's
    /// or of the trunk's run reads them.
    #[tokio::test]
    async fn a_proposed_or_a_shadow_run_reads_no_schedule_of_its_person() {
        use super::super::run_input_tests::with_run_of;
        use crate::domain::execution::STARTED_FROM_INPUT_KEY;
        let mut h = harness().await;
        let schedules = Arc::new(ScheduleService::new(
            Arc::new(InMemoryScheduleRepository::new()),
            Arc::new(HeldSchedules::default()),
            Arc::new(StartingRuns::default()),
        ));
        h.service = h.service.with_schedule_service(schedules);
        let person = h.session_for(ExecutionId::new()).await;
        let given = draft(json!({
            "input": { "folder": "receipts" },
            "contexts": { "imap": BINDING },
        }));
        let made = h
            .route_tool(&person, "aegis.schedule.create", given, None)
            .await
            .expect("create answers");
        let id = made["schedule"]["id"].as_str();
        let id = id.unwrap_or_else(|| panic!("{made}")).to_string();
        let args = json!({ "schedule_id": id });
        let started = h
            .route_tool(&person, "aegis.schedule.run_now", args.clone(), None)
            .await
            .expect("run_now answers");
        let fired = started["run"]["execution_id"].as_str();
        let fired = fired.unwrap_or_else(|| panic!("{started}")).to_string();
        let reads = [
            ("aegis.schedule.list", json!({})),
            ("aegis.schedule.get", args.clone()),
            ("aegis.schedule.runs", args),
        ];

        for held in [
            json!({ "carbon_pipeline": { "proposed": true } }),
            json!({ STARTED_FROM_INPUT_KEY: { "as": "shadow" } }),
        ] {
            let case = held.to_string();
            h = with_run_of(h, held).await;
            for (tool, args) in reads.clone() {
                let refused = match h.call_as(h.step_execution, tool, args).await {
                    Err(e) => e.to_string(),
                    Ok(answer) => panic!("{case} {tool} answered {answer:?}"),
                };
                let says = format!("{tool} is refused: ");
                assert!(refused.contains(&says), "{case}: {refused}");
                for kept in [
                    id.as_str(),
                    fired.as_str(),
                    BINDING,
                    "Weekday triage",
                    "mail-triage",
                    "triage my inbox",
                    "receipts",
                ] {
                    assert!(!refused.contains(kept), "{case} {tool}: {refused}");
                }
            }
        }

        for open in [
            json!({ "carbon_pipeline": { "lane": "feat/x" } }),
            json!({}),
        ] {
            let case = open.to_string();
            h = with_run_of(h, open).await;
            let run = h.session_for(h.step_execution).await;
            let mut answers = Vec::new();
            for (tool, args) in reads.clone() {
                let answer = h.route_tool(&run, tool, args, None).await;
                answers.push(answer.expect("a read is answered"));
            }
            let [list, get, runs] = &answers[..] else {
                panic!("{case}: {answers:?}");
            };
            assert_eq!(list["schedules"][0]["id"], id, "{case}: {list}");
            assert_eq!(
                get["schedule"]["input"]["folder"], "receipts",
                "{case}: {get}"
            );
            assert_eq!(runs["runs"][0]["execution_id"], fired, "{case}: {runs}");
        }
    }

    /// A refusal of the service is answered with its sentence, and a node
    /// with no schedule service answers every tool as unavailable.
    #[tokio::test]
    async fn a_refusal_is_answered_with_its_sentence_and_no_service_is_unavailable() {
        let (h, _) = with_schedules().await;
        let token = h.session_for(ExecutionId::new()).await;
        let mut no_timing = draft(json!({}));
        no_timing.as_object_mut().unwrap().remove("recurrence");
        let refused = h
            .route_tool(&token, "aegis.schedule.create", no_timing, None)
            .await
            .expect("create answers");

        let bare = harness().await;
        let bare_token = bare.session_for(ExecutionId::new()).await;
        let unavailable = bare
            .route_tool(&bare_token, "aegis.schedule.list", json!({}), None)
            .await
            .expect("list answers");
        assert_eq!(
            (refused, unavailable),
            (
                json!({ "tool": "aegis.schedule.create", "error": TIMING_REFUSAL }),
                json!({ "tool": "aegis.schedule.list", "error": UNAVAILABLE_REFUSAL }),
            ),
            "a refusal was not answered with its sentence"
        );
    }

    /// Run now: `aegis.schedule.run_now` starts one run of the caller's own
    /// paused schedule and answers the run as the runs route lists it
    /// (outcome `started`, no scheduled time); pressed again while that run
    /// is still running it is refused with the overlap sentence.
    #[tokio::test]
    async fn run_now_starts_the_callers_schedule_and_answers_the_run_view() {
        let mut h = harness().await;
        let runs = Arc::new(StartingRuns::default());
        let schedules = Arc::new(ScheduleService::new(
            Arc::new(InMemoryScheduleRepository::new()),
            Arc::new(HeldSchedules::default()),
            runs.clone(),
        ));
        h.service = h.service.with_schedule_service(schedules.clone());
        let token = h.session_for(ExecutionId::new()).await;
        let made = h
            .route_tool(&token, "aegis.schedule.create", draft(json!({})), None)
            .await
            .expect("create answers");
        let id = made["schedule"]["id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        h.route_tool(
            &token,
            "aegis.schedule.pause",
            json!({ "schedule_id": id }),
            None,
        )
        .await
        .expect("pause answers");

        let pressed = h
            .route_tool(
                &token,
                "aegis.schedule.run_now",
                json!({ "schedule_id": id }),
                None,
            )
            .await
            .unwrap_or_else(|e| json!({ "refused": e.to_string() }));
        let listed = schedules
            .runs(
                &ScheduleReader::Owner { sub: USER.into() },
                ScheduleId::parse(&id).unwrap_or_default(),
                20,
            )
            .await
            .unwrap_or_default();
        runs.1.store(true, std::sync::atomic::Ordering::SeqCst);
        let again = h
            .route_tool(
                &token,
                "aegis.schedule.run_now",
                json!({ "schedule_id": id }),
                None,
            )
            .await
            .unwrap_or_else(|e| json!({ "refused": e.to_string() }));
        assert_eq!(
            (
                pressed["run"]["outcome"].clone(),
                pressed["run"]["scheduled_time"].clone(),
                pressed.clone(),
                again,
                runs.0.lock().unwrap().clone(),
            ),
            (
                json!("started"),
                Value::Null,
                json!({ "run": listed.first().map(schedule_run_view) }),
                json!({ "tool": "aegis.schedule.run_now", "error": OVERLAP_REFUSAL }),
                vec![USER.to_string()],
            ),
            "aegis.schedule.run_now did not start the caller's schedule and answer its run"
        );
    }

    /// Starts every run, and keeps the scopes each was started with.
    #[derive(Default)]
    struct ScopedRuns(StdMutex<Vec<Option<Vec<String>>>>);

    #[async_trait::async_trait]
    impl ScheduledRunPort for ScopedRuns {
        async fn start(&self, schedule: &Schedule, _: &UserIdentity) -> Result<ExecutionId, String> {
            self.0.lock().unwrap().push(schedule.key_scopes.clone());
            Ok(ExecutionId::new())
        }
        async fn run_status(
            &self,
            _: TargetKind,
            _: &TenantId,
            _: ExecutionId,
        ) -> anyhow::Result<Option<ExecutionStatus>> {
            Ok(Some(ExecutionStatus::Completed))
        }
    }

    /// aa ITEM-417: a schedule's run carries the scopes of the key that made
    /// the schedule, and one another key asks for now what both hold.
    #[tokio::test]
    async fn a_schedules_run_carries_the_scopes_of_the_key_that_made_it() {
        let mut h = harness().await;
        let runs = Arc::new(ScopedRuns::default());
        h.service = h
            .service
            .with_schedule_service(Arc::new(ScheduleService::new(
                Arc::new(InMemoryScheduleRepository::new()),
                Arc::new(HeldSchedules::default()),
                runs.clone(),
            )));
        let owner = UserIdentity {
            sub: USER.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
                zaru_tier: crate::domain::iam::ZaruTier::Pro,
                tenant_id: h.tenant.clone(),
            },
        };
        let names = |held: &[&str]| held.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let made_with = names(&["schedule:write", "agent:execute", "workflow:run"]);
        let made = h
            .service
            .schedule_tool_answer(
                "aegis.schedule.create",
                &draft(json!({})),
                Some(&owner),
                &h.tenant,
                Some(&made_with),
            )
            .await
            .expect("the schedule is made");
        let id = json!({ "schedule_id": made["schedule"]["id"] });
        let asks_now = names(&["agent:execute", "agent:deploy"]);
        for held in [None, Some(&asks_now)] {
            h.service
                .schedule_tool_answer(
                    "aegis.schedule.run_now",
                    &id,
                    Some(&owner),
                    &h.tenant,
                    held,
                )
                .await
                .expect("the schedule runs");
        }
        assert_eq!(
            *runs.0.lock().unwrap(),
            vec![Some(made_with), Some(names(&["agent:execute"]))]
        );
    }

    #[test]
    fn meta_contexts_are_written_back_as_a_contexts_value() {
        let one = "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";
        let two = "5a6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";
        let given = json!({ "imap": one, "nuclear-notes": [one, two], "github": null });
        let contexts = ExecutionContexts::from_value(Some(&given));
        assert_eq!(
            contexts_value(&contexts),
            given,
            "the call's _meta.contexts was not written back as it was given"
        );
    }
}
