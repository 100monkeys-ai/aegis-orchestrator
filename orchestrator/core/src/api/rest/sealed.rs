// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Seal-on-rest: a REST action route takes a SEAL envelope.
//!
//! Every REST action route runs the pipeline `POST /v1/seal/invoke` runs:
//! the envelope's attestation, then the policy of the profile its session is
//! tied to, then the card or always-allow. A route does not run its effect
//! itself. It checks that the envelope's payload is a `tools/call` of the
//! route's tool, with arguments that agree with the route's path, and hands
//! the envelope to the [`SealedToolPipeline`]. So the provenance chain runs
//! from the attested principal through the profile and the approval to the
//! effect, whichever interface carried the call, and a refusal has the
//! invoke route's shape ([`invoke_refusal_response`]).
//!
//! A route group's callers move onto envelopes one group at a time. Until a
//! group is listed in [`ENFORCED`], a request without an envelope still
//! takes the route's bearer path; once listed, it is refused with
//! `401 seal_envelope_required`. Every group is listed by the move's end.

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::application::tool_invocation_service::ToolInvocationService;
use crate::domain::seal_session::SealSessionError;
use crate::domain::secrets::SensitiveString;
use crate::infrastructure::seal::envelope::SealEnvelope;

/// A SEAL envelope as a route's JSON body carries it.
#[derive(serde::Deserialize)]
pub struct HttpSealEnvelope {
    pub protocol: Option<String>,
    /// The session's bearer token. Prints redacted.
    pub security_token: SensitiveString,
    pub signature: String,
    pub payload: Value,
    pub timestamp: Option<String>,
}

/// The pipeline a sealed call runs: attestation, the profile's policy, the
/// card or always-allow, then the tool. [`ToolInvocationService`] is it.
#[async_trait]
pub trait SealedToolPipeline: Send + Sync {
    /// Runs the envelope's `tools/call`, with its payload's `params._meta`.
    async fn invoke(
        &self,
        envelope: &SealEnvelope,
        meta: Option<&Value>,
    ) -> Result<Value, SealSessionError>;
}

#[async_trait]
impl SealedToolPipeline for ToolInvocationService {
    async fn invoke(
        &self,
        envelope: &SealEnvelope,
        meta: Option<&Value>,
    ) -> Result<Value, SealSessionError> {
        self.invoke_tool_with_meta(envelope, meta).await
    }
}

/// The REST route groups whose action routes move onto envelopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteGroup {
    /// Edge spokes, rings, fleet and daemon releases.
    Edge,
    /// Host and provider states and registrations.
    States,
}

/// The groups whose action routes take only a SEAL envelope.
pub const ENFORCED: &[RouteGroup] = &[];

impl RouteGroup {
    pub fn enforced(self) -> bool {
        ENFORCED.contains(&self)
    }
}

/// A REST action route that takes a SEAL envelope.
#[derive(Debug)]
pub struct SealedRoute {
    pub method: &'static str,
    /// The route's template; `{x}` is one path segment.
    pub path: &'static str,
    pub group: RouteGroup,
    pub tool: &'static str,
    /// The tool argument the path's segment fixes.
    pub bound: Option<&'static str>,
}

const fn route(
    method: &'static str,
    path: &'static str,
    group: RouteGroup,
    tool: &'static str,
    bound: Option<&'static str>,
) -> SealedRoute {
    SealedRoute {
        method,
        path,
        group,
        tool,
        bound,
    }
}

/// Every REST action route that takes a SEAL envelope. On these, the
/// envelope is the credential: a request with no bearer reaches the route
/// when its body is an envelope (ADR-157 Updates, 2026-12-12).
pub const SEALED_ROUTES: &[SealedRoute] = {
    use RouteGroup::{Edge, States};
    &[
        route(
            "POST",
            "/v1/edge/spokes",
            Edge,
            "aegis.edge.spoke.register",
            None,
        ),
        route(
            "DELETE",
            "/v1/edge/spokes/{id}",
            Edge,
            "aegis.edge.spoke.delete",
            Some("spoke_id"),
        ),
        route(
            "POST",
            "/v1/edge/spokes/{id}/bootstrap",
            Edge,
            "aegis.edge.spoke.bootstrap",
            Some("spoke_id"),
        ),
        route(
            "POST",
            "/v1/edge/daemon-releases",
            Edge,
            "aegis.edge.daemon.release",
            None,
        ),
        route(
            "POST",
            "/v1/edge/rings",
            Edge,
            "aegis.edge.ring.declare",
            None,
        ),
        route(
            "POST",
            "/v1/edge/fleet/invoke",
            Edge,
            "aegis.edge.fleet.invoke",
            None,
        ),
        route(
            "POST",
            "/v1/edge/fleet/{id}/cancel",
            Edge,
            "aegis.edge.fleet.cancel",
            Some("fleet_command_id"),
        ),
        route(
            "POST",
            "/v1/host-states",
            States,
            "aegis.host_state.create",
            None,
        ),
        route(
            "POST",
            "/v1/host-states/validate",
            States,
            "aegis.host_state.validate",
            None,
        ),
        route(
            "PUT",
            "/v1/host-states/{name}",
            States,
            "aegis.host_state.update",
            Some("name"),
        ),
        route(
            "DELETE",
            "/v1/host-states/{name}",
            States,
            "aegis.host_state.archive",
            Some("name"),
        ),
        route(
            "POST",
            "/v1/host-states/{name}/plan",
            States,
            "aegis.host_state.plan",
            Some("name"),
        ),
        route(
            "POST",
            "/v1/host-states/{name}/apply",
            States,
            "aegis.host_state.apply",
            Some("name"),
        ),
        route(
            "POST",
            "/v1/provider-states",
            States,
            "aegis.provider_state.create",
            None,
        ),
        route(
            "POST",
            "/v1/provider-states/validate",
            States,
            "aegis.provider_state.validate",
            None,
        ),
        route(
            "PUT",
            "/v1/provider-states/{name}",
            States,
            "aegis.provider_state.update",
            Some("name"),
        ),
        route(
            "DELETE",
            "/v1/provider-states/{name}",
            States,
            "aegis.provider_state.archive",
            Some("name"),
        ),
        route(
            "POST",
            "/v1/provider-registrations",
            States,
            "aegis.provider_state.provider.put",
            None,
        ),
        route(
            "PUT",
            "/v1/provider-registrations/{name}",
            States,
            "aegis.provider_state.provider.put",
            Some("registration.name"),
        ),
        route(
            "DELETE",
            "/v1/provider-registrations/{name}",
            States,
            "aegis.provider_state.provider.delete",
            Some("name"),
        ),
    ]
};

/// The sealed action route a request's method and path name, if any.
pub fn sealed_route(method: &str, path: &str) -> Option<&'static SealedRoute> {
    SEALED_ROUTES.iter().find(|route| {
        route.method == method && {
            let mut template = route.path.split('/');
            let mut given = path.split('/');
            loop {
                match (template.next(), given.next()) {
                    (None, None) => break true,
                    (Some(t), Some(g)) if t.starts_with('{') && !g.is_empty() => {}
                    (Some(t), Some(g)) if t == g => {}
                    _ => break false,
                }
            }
        }
    })
}

/// The most a bearer-less request's body is read to see if it is an
/// envelope: axum's default body limit.
pub const ENVELOPE_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// A request with no bearer, admitted when it calls a sealed action route
/// with an envelope as its body; the body is put back whole. Anything else
/// is `None`, and is refused as a request with no bearer is.
pub async fn admit_envelope(request: axum::extract::Request) -> Option<axum::extract::Request> {
    sealed_route(request.method().as_str(), request.uri().path())?;
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, ENVELOPE_BODY_LIMIT).await.ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    is_envelope(&value)
        .then(|| axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes)))
}

/// What a REST action request carried.
pub enum RestCall {
    /// A SEAL envelope whose payload calls the route's tool.
    Sealed(SealEnvelope),
    /// No envelope: the route's bearer path, while its group is not enforced.
    Bearer(Value),
}

/// Whether a JSON body is a SEAL envelope rather than a route's plain body.
pub fn is_envelope(body: &Value) -> bool {
    ["protocol", "security_token", "signature", "payload"]
        .iter()
        .all(|field| body.get(field).is_some())
}

/// A refusal of a REST action request, boxed: a [`Response`] is large to
/// carry in every `Result`.
pub type Refusal = Box<Response>;

fn refused(status: StatusCode, code: &str, message: String) -> Refusal {
    tracing::info!(code, status = status.as_u16(), %message, "rest call refused");
    Box::new((status, Json(json!({ "error": code, "message": message }))).into_response())
}

/// Reads a REST action request for `tool`. `bound` names the tool arguments
/// the route's path fixes, with the path's values: an envelope's arguments
/// must carry each, equal, so an envelope signed for one resource is not
/// replayed at another's URL.
pub fn rest_call(
    group: RouteGroup,
    tool: &str,
    bound: &[(&str, &str)],
    body: Value,
) -> Result<RestCall, Refusal> {
    if !is_envelope(&body) {
        if group.enforced() {
            return Err(refused(
                StatusCode::UNAUTHORIZED,
                "seal_envelope_required",
                format!("this route takes a SEAL envelope calling {tool}"),
            ));
        }
        return Ok(RestCall::Bearer(body));
    }
    let request: HttpSealEnvelope = serde_json::from_value(body).map_err(|e| {
        refused(
            StatusCode::BAD_REQUEST,
            "malformed_envelope",
            format!("the SEAL envelope could not be read: {e}"),
        )
    })?;
    let (Some(protocol), Some(timestamp)) = (request.protocol, request.timestamp) else {
        return Err(refused(
            StatusCode::BAD_REQUEST,
            "malformed_envelope",
            "a SEAL envelope needs 'protocol' and 'timestamp'".to_string(),
        ));
    };
    let payload = &request.payload;
    if payload.get("method").and_then(Value::as_str) != Some("tools/call") {
        return Err(refused(
            StatusCode::BAD_REQUEST,
            "route_mismatch",
            "the envelope's payload must be a tools/call".to_string(),
        ));
    }
    let params = payload.get("params");
    if params.and_then(|p| p.get("name")).and_then(Value::as_str) != Some(tool) {
        return Err(refused(
            StatusCode::BAD_REQUEST,
            "route_mismatch",
            format!("this route calls {tool}"),
        ));
    }
    let arguments = params.and_then(|p| p.get("arguments"));
    for (arg, value) in bound {
        // `registration.name`: a field of an argument.
        let given = arg
            .split('.')
            .fold(arguments, |at, field| at.and_then(|v| v.get(field)))
            .and_then(Value::as_str);
        if given != Some(*value) {
            return Err(refused(
                StatusCode::BAD_REQUEST,
                "route_mismatch",
                format!("the envelope's argument '{arg}' does not match the route"),
            ));
        }
    }
    Ok(RestCall::Sealed(SealEnvelope {
        protocol,
        security_token: request.security_token,
        signature: request.signature,
        payload: request.payload,
        timestamp,
    }))
}

/// What a REST action route does with a request.
pub enum Routed {
    /// Answered here: the sealed call's result or refusal, or the request's
    /// refusal.
    Answered(Response),
    /// No envelope, and the route's group is not enforced: the route's own
    /// body for its bearer path, `null` when it had none.
    Plain(Value),
}

/// Reads a REST action request for `tool` (see [`rest_call`]) and runs a
/// sealed one through `pipeline`. A body that is not JSON is refused; an
/// empty one is a plain `null`.
pub async fn route_action(
    pipeline: Option<&dyn SealedToolPipeline>,
    group: RouteGroup,
    tool: &str,
    bound: &[(&str, &str)],
    body: &[u8],
) -> Routed {
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        Value::Null
    } else {
        match serde_json::from_slice(body) {
            Ok(body) => body,
            Err(e) => {
                return Routed::Answered(*refused(
                    StatusCode::BAD_REQUEST,
                    "malformed_body",
                    format!("the body is not JSON: {e}"),
                ))
            }
        }
    };
    match rest_call(group, tool, bound, body) {
        Err(refusal) => Routed::Answered(*refusal),
        Ok(RestCall::Bearer(body)) => Routed::Plain(body),
        Ok(RestCall::Sealed(envelope)) => match pipeline {
            Some(pipeline) => Routed::Answered(run_sealed(pipeline, envelope).await),
            None => Routed::Answered(*refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "seal_unavailable",
                format!("this node runs no SEAL pipeline for {tool}"),
            )),
        },
    }
}

/// Runs a sealed REST call through the pipeline: `200` with the tool's
/// result, `202` with it when the call waits on a card (its
/// `status: approval_pending` and the card's id), or the invoke route's
/// refusal.
pub async fn run_sealed(pipeline: &dyn SealedToolPipeline, envelope: SealEnvelope) -> Response {
    let meta = envelope
        .payload
        .get("params")
        .and_then(|p| p.get("_meta"))
        .cloned();
    match pipeline.invoke(&envelope, meta.as_ref()).await {
        Ok(result) => (status_of(&result), Json(result)).into_response(),
        Err(e) => invoke_refusal_response(&e, &envelope.payload),
    }
}

fn status_of(result: &Value) -> StatusCode {
    if result.get("status").and_then(Value::as_str) == Some("approval_pending") {
        StatusCode::ACCEPTED
    } else {
        StatusCode::OK
    }
}

/// The seconds an upstream failure's answer asks the caller to wait
/// (`Retry-After`; AEGIS ADR-035, Update of 2026-10-08 (U1)).
const UPSTREAM_RETRY_AFTER_SECONDS: u64 = 5;

/// The answer of `POST /v1/seal/invoke` to a refusal (AEGIS ADR-035, Update
/// of 2026-10-04, R1 to R4): ADR-035's own error shape,
/// `{"protocol","request_id","status","error":{"code","message","context","tool"}}`,
/// with `error.needs` beside them on a refusal that carries one,
/// with the status and stable code of [`SealSessionError::refusal`]. The
/// route has no request id for a call, so one is minted here and is the
/// correlation id: the log line carries it. An internal failure's detail is
/// written only to the log, at error level; a caller-facing refusal is logged
/// at info with its code and the refusal as the service built it. `tool` is the name the caller sent; `context` is
/// null, because the answer is built from the error, which does not carry
/// the session's context name.
pub fn invoke_refusal_response(
    e: &SealSessionError,
    payload: &serde_json::Value,
) -> axum::response::Response {
    let refusal = e.refusal();
    let request_id = uuid::Uuid::new_v4().to_string();
    let tool = payload
        .get("params")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str());
    let rpc_id = payload.get("id").map(|id| id.to_string());
    if refusal.internal {
        tracing::error!(
            target: "aegis::seal::invoke",
            request_id = %request_id,
            code = refusal.code,
            tool = tool.unwrap_or(""),
            rpc_id = rpc_id.as_deref().unwrap_or(""),
            error = %e,
            "tool invocation failed"
        );
    } else {
        tracing::info!(
            target: "aegis::seal::invoke",
            request_id = %request_id,
            code = refusal.code,
            tool = tool.unwrap_or(""),
            rpc_id = rpc_id.as_deref().unwrap_or(""),
            error = %e,
            "tool invocation refused"
        );
    }
    let status =
        StatusCode::from_u16(refusal.http_status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut body = serde_json::json!({
        "protocol": "seal/v1",
        "request_id": request_id,
        "status": refusal.status,
        "error": {
            "code": refusal.code,
            "message": refusal.message,
            "context": serde_json::Value::Null,
            "tool": tool,
        },
    });
    // Zaru ADR-0070 D1 (a), D5: a refusal for a missing connection or
    // profile says beside its sentence what is missing and where it is
    // resolved; every other refusal carries no `needs`.
    if let Some(needs) = &refusal.needs {
        body["error"]["needs"] = serde_json::json!(needs);
    }
    let body = Json(body);
    let mut headers = HeaderMap::new();
    if refusal.code == "UPSTREAM_UNAVAILABLE" {
        // AEGIS ADR-035, Update of 2026-10-08 (U1): an upstream failure is
        // 503 with `Retry-After`, so the caller waits before it tries again.
        headers.insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from(UPSTREAM_RETRY_AFTER_SECONDS),
        );
    }
    if let Some(limit) = refusal.rate_limit {
        // AEGIS ADR-072 §9: a 429 carries Retry-After and the X-RateLimit-* headers.
        let reset = chrono::Utc::now().timestamp() + limit.retry_after_seconds as i64;
        for (name, value) in [
            ("retry-after", limit.retry_after_seconds.to_string()),
            ("x-ratelimit-limit", limit.limit.to_string()),
            ("x-ratelimit-remaining", limit.remaining.to_string()),
            ("x-ratelimit-reset", reset.to_string()),
        ] {
            if let Ok(value) = axum::http::HeaderValue::from_str(&value) {
                headers.insert(name, value);
            }
        }
    }
    (status, headers, body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn envelope(tool: &str, arguments: Value) -> Value {
        json!({
            "protocol": "seal/v1",
            "security_token": "tok",
            "signature": "sig",
            "timestamp": "2026-12-12T00:00:00Z",
            "payload": {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments }
            }
        })
    }

    fn refusal_of(call: Result<RestCall, Refusal>) -> StatusCode {
        match call {
            Err(response) => response.status(),
            Ok(_) => panic!("the call was accepted"),
        }
    }

    const APPLY: &str = "aegis.host_state.apply";

    #[test]
    fn an_envelope_calling_the_routes_tool_with_its_path_is_sealed() {
        let body = envelope(APPLY, json!({ "name": "web" }));
        let call = rest_call(RouteGroup::States, APPLY, &[("name", "web")], body);
        assert!(matches!(call, Ok(RestCall::Sealed(_))));
    }

    #[test]
    fn an_envelope_for_another_tool_is_refused() {
        let body = envelope("aegis.host_state.plan", json!({ "name": "web" }));
        let call = rest_call(RouteGroup::States, APPLY, &[("name", "web")], body);
        assert_eq!(refusal_of(call), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn an_envelope_signed_for_another_resource_is_refused() {
        let body = envelope(APPLY, json!({ "name": "db" }));
        let call = rest_call(RouteGroup::States, APPLY, &[("name", "web")], body);
        assert_eq!(refusal_of(call), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn a_payload_that_is_not_a_tool_call_is_refused() {
        let mut body = envelope(APPLY, json!({ "name": "web" }));
        body["payload"]["method"] = json!("tools/list");
        let call = rest_call(RouteGroup::States, APPLY, &[], body);
        assert_eq!(refusal_of(call), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn an_envelope_without_protocol_or_timestamp_is_refused() {
        let mut body = envelope(APPLY, json!({}));
        body["timestamp"] = Value::Null;
        let call = rest_call(RouteGroup::States, APPLY, &[], body);
        assert_eq!(refusal_of(call), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn a_plain_body_takes_the_bearer_path_only_while_its_group_is_not_enforced() {
        for group in [RouteGroup::Edge, RouteGroup::States] {
            let call = rest_call(group, APPLY, &[], json!({ "name": "web" }));
            if group.enforced() {
                assert_eq!(refusal_of(call), StatusCode::UNAUTHORIZED);
            } else {
                assert!(matches!(call, Ok(RestCall::Bearer(_))));
            }
        }
    }

    #[test]
    fn a_bound_field_of_an_argument_must_match_the_route() {
        const PUT: &str = "aegis.provider_state.provider.put";
        let bound = [("registration.name", "ovh")];
        let body = envelope(PUT, json!({ "registration": { "name": "ovh" } }));
        assert!(matches!(
            rest_call(RouteGroup::States, PUT, &bound, body),
            Ok(RestCall::Sealed(_))
        ));
        let body = envelope(PUT, json!({ "registration": { "name": "gcp" } }));
        assert_eq!(
            refusal_of(rest_call(RouteGroup::States, PUT, &bound, body)),
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn a_routed_request_is_sealed_plain_or_refused() {
        let pipeline = Pipeline::answering(Ok(json!({ "ok": true })));
        let sealed = envelope(APPLY, json!({ "name": "web" })).to_string();
        let bound = [("name", "web")];
        match route_action(
            Some(&pipeline),
            RouteGroup::States,
            APPLY,
            &bound,
            sealed.as_bytes(),
        )
        .await
        {
            Routed::Answered(r) => assert_eq!(r.status(), StatusCode::OK),
            Routed::Plain(_) => panic!("an envelope took the bearer path"),
        }
        assert_eq!(pipeline.seen.lock().unwrap().len(), 1);
        if !RouteGroup::States.enforced() {
            assert!(matches!(
                route_action(None, RouteGroup::States, APPLY, &bound, b"").await,
                Routed::Plain(Value::Null)
            ));
        }
        match route_action(None, RouteGroup::States, APPLY, &bound, b"{not json").await {
            Routed::Answered(r) => assert_eq!(r.status(), StatusCode::BAD_REQUEST),
            Routed::Plain(_) => panic!("a body that is not JSON was taken"),
        }
        match route_action(None, RouteGroup::States, APPLY, &bound, sealed.as_bytes()).await {
            Routed::Answered(r) => assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE),
            Routed::Plain(_) => panic!("an envelope took the bearer path"),
        }
    }

    #[test]
    fn a_sealed_action_route_is_found_by_its_method_and_path() {
        let found = |method, path| sealed_route(method, path).map(|r| r.tool);
        assert_eq!(found("POST", "/v1/host-states/web/apply"), Some(APPLY));
        assert_eq!(
            found("POST", "/v1/host-states/validate"),
            Some("aegis.host_state.validate")
        );
        assert_eq!(
            found("PUT", "/v1/host-states/web"),
            Some("aegis.host_state.update")
        );
        assert_eq!(
            found("DELETE", "/v1/edge/spokes/abc"),
            Some("aegis.edge.spoke.delete")
        );
        assert_eq!(found("GET", "/v1/host-states/web"), None);
        assert_eq!(found("POST", "/v1/host-states/web/apply/x"), None);
        assert_eq!(found("POST", "/v1/host-states//apply"), None);
        assert_eq!(found("POST", "/v1/agents"), None);
    }

    /// Every sealed action route names a tool the orchestrator has, and
    /// every edge or state action route the edge router serves is sealed
    /// but the preview, which acts on nothing.
    #[test]
    fn every_sealed_route_names_a_builtin_tool() {
        use crate::infrastructure::tool_router::BuiltinToolDefinition;
        for route in SEALED_ROUTES {
            assert!(
                BuiltinToolDefinition::lookup(route.tool).is_some(),
                "{} {} names {}, which is not a tool",
                route.method,
                route.path,
                route.tool
            );
        }
        for (method, path) in [
            ("POST", "/v1/edge/enrollment-tokens"),
            ("PATCH", "/v1/edge/hosts/{id}"),
            ("DELETE", "/v1/edge/hosts/{id}"),
            ("POST", "/v1/edge/groups"),
            ("PATCH", "/v1/edge/groups/{id}"),
            ("DELETE", "/v1/edge/groups/{id}"),
            ("DELETE", "/v1/edge/rings/{id}"),
        ] {
            assert!(
                SEALED_ROUTES
                    .iter()
                    .any(|r| r.method == method && r.path == path),
                "{method} {path} is not sealed"
            );
        }
    }

    /// Records each call and answers with what it was given.
    struct Pipeline {
        answer: Mutex<Option<Result<Value, SealSessionError>>>,
        seen: Mutex<Vec<(Value, Option<Value>)>>,
    }

    impl Pipeline {
        fn answering(answer: Result<Value, SealSessionError>) -> Self {
            Self {
                answer: Mutex::new(Some(answer)),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl SealedToolPipeline for Pipeline {
        async fn invoke(
            &self,
            envelope: &SealEnvelope,
            meta: Option<&Value>,
        ) -> Result<Value, SealSessionError> {
            self.seen
                .lock()
                .unwrap()
                .push((envelope.payload.clone(), meta.cloned()));
            self.answer.lock().unwrap().take().expect("one call")
        }
    }

    fn sealed(arguments: Value) -> SealEnvelope {
        let mut body = envelope(APPLY, arguments);
        body["payload"]["params"]["_meta"] = json!({ "contexts": {} });
        match rest_call(RouteGroup::States, APPLY, &[], body) {
            Ok(RestCall::Sealed(envelope)) => envelope,
            _ => panic!("not sealed"),
        }
    }

    #[tokio::test]
    async fn a_sealed_call_runs_the_pipeline_with_its_payload_and_meta() {
        let pipeline = Pipeline::answering(Ok(json!({ "ok": true })));
        let response = run_sealed(&pipeline, sealed(json!({ "name": "web" }))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let seen = pipeline.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0["params"]["arguments"]["name"], "web");
        assert_eq!(seen[0].1, Some(json!({ "contexts": {} })));
    }

    #[tokio::test]
    async fn a_call_waiting_on_a_card_answers_202() {
        let pipeline = Pipeline::answering(Ok(json!({
            "status": "approval_pending",
            "approval_id": "card-1"
        })));
        let response = run_sealed(&pipeline, sealed(json!({}))).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn a_refusal_answers_in_the_invoke_routes_shape() {
        let pipeline =
            Pipeline::answering(Err(SealSessionError::MalformedPayload("no".to_string())));
        let response = run_sealed(&pipeline, sealed(json!({}))).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["protocol"], "seal/v1");
        assert_eq!(body["error"]["tool"], APPLY);
    }
}
