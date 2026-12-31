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
//! A route has no bearer path: a request without an envelope, a bearer
//! alone included, is refused `401 seal_envelope_required` before anything
//! runs.

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use super::edge::ApiError;
use crate::application::refusal_cause::{noting, RefusalCause};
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
        self.invoke_at_route(envelope, meta).await
    }
}

/// A REST action route that takes a SEAL envelope.
#[derive(Debug)]
pub struct SealedRoute {
    pub method: &'static str,
    /// The route's template; `{x}` is one path segment.
    pub path: &'static str,
    pub tool: &'static str,
    /// The tool argument the path's segment fixes.
    pub bound: Option<&'static str>,
}

const fn route(
    method: &'static str,
    path: &'static str,
    tool: &'static str,
    bound: Option<&'static str>,
) -> SealedRoute {
    SealedRoute {
        method,
        path,
        tool,
        bound,
    }
}

/// Every REST action route that takes a SEAL envelope. On these, the
/// envelope is the credential: a request with no bearer reaches the route
/// when its body is an envelope (ADR-157 Updates, 2026-12-12).
#[rustfmt::skip]
pub const SEALED_ROUTES: &[SealedRoute] = &[
    route("POST", "/v1/edge/enrollment-tokens", "aegis.edge.enrollment.issue", None),
    route("PATCH", "/v1/edge/hosts/{id}", "aegis.edge.host.update", Some("node_id")),
    route("DELETE", "/v1/edge/hosts/{id}", "aegis.edge.host.revoke", Some("node_id")),
    route("POST", "/v1/edge/groups", "aegis.edge.group.create", None),
    route("PATCH", "/v1/edge/groups/{id}", "aegis.edge.group.update", Some("group_id")),
    route("DELETE", "/v1/edge/groups/{id}", "aegis.edge.group.delete", Some("group_id")),
    route("DELETE", "/v1/edge/rings/{id}", "aegis.edge.ring.delete", Some("ring_id")),
    route("POST", "/v1/edge/spokes", "aegis.edge.spoke.register", None),
    route("DELETE", "/v1/edge/spokes/{id}", "aegis.edge.spoke.delete", Some("spoke_id")),
    route("POST", "/v1/edge/spokes/{id}/bootstrap", "aegis.edge.spoke.bootstrap", Some("spoke_id")),
    route("POST", "/v1/edge/daemon-releases", "aegis.edge.daemon.release", None),
    route("POST", "/v1/edge/rings", "aegis.edge.ring.declare", None),
    route("POST", "/v1/edge/fleet/invoke", "aegis.edge.fleet.invoke", None),
    route("POST", "/v1/edge/fleet/{id}/cancel", "aegis.edge.fleet.cancel", Some("fleet_command_id")),
    route("POST", "/v1/host-states", "aegis.host_state.create", None),
    route("POST", "/v1/host-states/validate", "aegis.host_state.validate", None),
    route("PUT", "/v1/host-states/{name}", "aegis.host_state.update", Some("name")),
    route("DELETE", "/v1/host-states/{name}", "aegis.host_state.archive", Some("name")),
    route("POST", "/v1/host-states/{name}/plan", "aegis.host_state.plan", Some("name")),
    route("POST", "/v1/host-states/{name}/apply", "aegis.host_state.apply", Some("name")),
    route("POST", "/v1/provider-states", "aegis.provider_state.create", None),
    route("POST", "/v1/provider-states/validate", "aegis.provider_state.validate", None),
    route("PUT", "/v1/provider-states/{name}", "aegis.provider_state.update", Some("name")),
    route("DELETE", "/v1/provider-states/{name}", "aegis.provider_state.archive", Some("name")),
    route("POST", "/v1/provider-states/{name}/plan", "aegis.provider_state.plan", Some("name")),
    route("POST", "/v1/provider-states/{name}/apply", "aegis.provider_state.apply", Some("name")),
    route("POST", "/v1/provider-registrations", "aegis.provider_state.provider.put", None),
    route("PUT", "/v1/provider-registrations/{name}", "aegis.provider_state.provider.put", Some("registration.name")),
    route("DELETE", "/v1/provider-registrations/{name}", "aegis.provider_state.provider.delete", Some("name")),
    route("POST", "/v1/vault/secrets/list", "aegis.secret.list", None),
    route("POST", "/v1/vault/secrets", "aegis.secret.write", None),
    route("POST", "/v1/vault/secrets/delete", "aegis.secret.delete", None),
];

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
/// replayed at another's URL. A body that is not an envelope is refused
/// `401 seal_envelope_required`.
pub fn rest_call(tool: &str, bound: &[(&str, &str)], body: Value) -> Result<SealEnvelope, Refusal> {
    if !is_envelope(&body) {
        return Err(refused(
            StatusCode::UNAUTHORIZED,
            "seal_envelope_required",
            format!("this route takes a SEAL envelope calling {tool}"),
        ));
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
    Ok(SealEnvelope {
        protocol,
        security_token: request.security_token,
        signature: request.signature,
        payload: request.payload,
        timestamp,
    })
}

/// Answers a REST action request for `tool` (see [`rest_call`]): a sealed
/// call runs through `pipeline`; anything else is refused. A body that is
/// not JSON is refused `400 malformed_body`; an empty one carries no
/// envelope.
pub async fn route_action(
    pipeline: Option<&dyn SealedToolPipeline>,
    tool: &str,
    bound: &[(&str, &str)],
    body: &[u8],
) -> Response {
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        Value::Null
    } else {
        match serde_json::from_slice(body) {
            Ok(body) => body,
            Err(e) => {
                return *refused(
                    StatusCode::BAD_REQUEST,
                    "malformed_body",
                    format!("the body is not JSON: {e}"),
                )
            }
        }
    };
    let envelope = match rest_call(tool, bound, body) {
        Ok(envelope) => envelope,
        Err(refusal) => return *refusal,
    };
    match pipeline {
        Some(pipeline) => run_sealed(pipeline, envelope).await,
        None => *refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "seal_unavailable",
            format!("this node runs no SEAL pipeline for {tool}"),
        ),
    }
}

/// What a call is answered that its person's standing choice denies.
const ALWAYS_DENIED: &str =
    "You chose to always deny this tool, so nothing was run. Change that choice to use it.";

/// Runs a sealed REST call through the pipeline: `200` with the tool's
/// result, `202` with it when the call waits on a card (its
/// `status: approval_pending` and the card's id), or the invoke route's
/// refusal.
///
/// A refusal of the tool itself is answered as a read route answers the same
/// cause, `{"status", "code", "message"}`, with the tool's sentence as the
/// message; one whose cause is not known is `500`.
pub async fn run_sealed(pipeline: &dyn SealedToolPipeline, envelope: SealEnvelope) -> Response {
    let params = envelope.payload.get("params");
    let meta = params.and_then(|p| p.get("_meta"));
    let tool = params
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (answer, noted) = noting(pipeline.invoke(&envelope, meta)).await;
    let cause_of = |sentence: &str| {
        noted
            .as_ref()
            .filter(|refusal| refusal.sentence == sentence)
            .map(|refusal| refusal.cause)
    };
    match answer {
        Ok(result) => {
            if let Some(sentence) = tools_refusal(&result, tool) {
                let cause = cause_of(sentence).unwrap_or(RefusalCause::Internal);
                return tool_refused(tool, cause, sentence);
            }
            if result.get("status").and_then(Value::as_str) == Some("auto_denied") {
                return tool_refused(tool, RefusalCause::Forbidden, ALWAYS_DENIED);
            }
            (status_of(&result), Json(result)).into_response()
        }
        Err(e) => {
            // The tool refused while the call's card was made.
            if let SealSessionError::InvalidArguments(sentence) = &e {
                if let Some(cause) = cause_of(sentence) {
                    return tool_refused(tool, cause, sentence);
                }
            }
            invoke_refusal_response(&e, &envelope.payload)
        }
    }
}

/// The sentence of an answer by which `tool` refuses its call:
/// `{"tool", "error"}`.
fn tools_refusal<'a>(result: &'a Value, tool: &str) -> Option<&'a str> {
    let named = result.get("tool").and_then(Value::as_str) == Some(tool);
    result
        .get("error")
        .and_then(Value::as_str)
        .filter(|_| named)
}

fn tool_refused(tool: &str, cause: RefusalCause, sentence: &str) -> Response {
    match cause {
        RefusalCause::Internal | RefusalCause::Unavailable => {
            tracing::error!(tool, ?cause, error = sentence, "rest action failed");
        }
        _ => tracing::info!(tool, ?cause, error = sentence, "rest action refused"),
    }
    ApiError::of(cause, sentence).into_response()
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

    fn refusal_of(call: Result<SealEnvelope, Refusal>) -> StatusCode {
        match call {
            Err(response) => response.status(),
            Ok(_) => panic!("the call was accepted"),
        }
    }

    const APPLY: &str = "aegis.host_state.apply";

    #[test]
    fn an_envelope_calling_the_routes_tool_with_its_path_is_sealed() {
        let body = envelope(APPLY, json!({ "name": "web" }));
        let call = rest_call(APPLY, &[("name", "web")], body);
        assert!(call.is_ok());
    }

    #[test]
    fn an_envelope_for_another_tool_is_refused() {
        let body = envelope("aegis.host_state.plan", json!({ "name": "web" }));
        let call = rest_call(APPLY, &[("name", "web")], body);
        assert_eq!(refusal_of(call), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn an_envelope_signed_for_another_resource_is_refused() {
        let body = envelope(APPLY, json!({ "name": "db" }));
        let call = rest_call(APPLY, &[("name", "web")], body);
        assert_eq!(refusal_of(call), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn a_payload_that_is_not_a_tool_call_is_refused() {
        let mut body = envelope(APPLY, json!({ "name": "web" }));
        body["payload"]["method"] = json!("tools/list");
        let call = rest_call(APPLY, &[], body);
        assert_eq!(refusal_of(call), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn an_envelope_without_protocol_or_timestamp_is_refused() {
        let mut body = envelope(APPLY, json!({}));
        body["timestamp"] = Value::Null;
        let call = rest_call(APPLY, &[], body);
        assert_eq!(refusal_of(call), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn a_body_that_is_not_an_envelope_is_refused_seal_envelope_required() {
        for body in [json!({ "name": "web" }), Value::Null] {
            let call = rest_call(APPLY, &[], body);
            assert_eq!(refusal_of(call), StatusCode::UNAUTHORIZED);
        }
    }

    #[test]
    fn a_bound_field_of_an_argument_must_match_the_route() {
        const PUT: &str = "aegis.provider_state.provider.put";
        let bound = [("registration.name", "ovh")];
        let body = envelope(PUT, json!({ "registration": { "name": "ovh" } }));
        assert!(rest_call(PUT, &bound, body).is_ok());
        let body = envelope(PUT, json!({ "registration": { "name": "gcp" } }));
        assert_eq!(
            refusal_of(rest_call(PUT, &bound, body)),
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn a_routed_request_is_sealed_or_refused() {
        let pipeline = Pipeline::answering(Ok(json!({ "ok": true })));
        let sealed = envelope(APPLY, json!({ "name": "web" })).to_string();
        let bound = [("name", "web")];
        let status = |r: Response| r.status();
        assert_eq!(
            status(route_action(Some(&pipeline), APPLY, &bound, sealed.as_bytes()).await),
            StatusCode::OK
        );
        assert_eq!(pipeline.seen.lock().unwrap().len(), 1);
        for plain in [&b""[..], br#"{"name":"web"}"#] {
            let r = route_action(Some(&pipeline), APPLY, &bound, plain).await;
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
            let body = axum::body::to_bytes(r.into_body(), usize::MAX)
                .await
                .unwrap();
            let body: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], "seal_envelope_required");
        }
        assert_eq!(pipeline.seen.lock().unwrap().len(), 1);
        assert_eq!(
            status(route_action(None, APPLY, &bound, b"{not json").await),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(route_action(None, APPLY, &bound, sealed.as_bytes()).await),
            StatusCode::SERVICE_UNAVAILABLE
        );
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
        assert_eq!(
            found("POST", "/v1/provider-states/edge-lb/plan"),
            Some("aegis.provider_state.plan")
        );
        assert_eq!(
            found("POST", "/v1/provider-states/edge-lb/apply"),
            Some("aegis.provider_state.apply")
        );
        // The workspace's vault (Jeshua, 2026-12-14: secrets management in
        // The Vault): the routes beside `/v1/vault/machine-read`.
        assert_eq!(
            found("POST", "/v1/vault/secrets/list"),
            Some("aegis.secret.list")
        );
        assert_eq!(
            found("POST", "/v1/vault/secrets"),
            Some("aegis.secret.write")
        );
        assert_eq!(
            found("POST", "/v1/vault/secrets/delete"),
            Some("aegis.secret.delete")
        );
        assert_eq!(found("GET", "/v1/vault/secrets"), None);
        assert_eq!(found("PUT", "/v1/vault/secrets"), None);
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
        match rest_call(APPLY, &[], body) {
            Ok(envelope) => envelope,
            Err(_) => panic!("not sealed"),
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

    /// A cause noted for another sentence says nothing of this one.
    #[tokio::test]
    async fn only_the_cause_of_the_answered_sentence_counts() {
        struct Refusing(&'static str);
        #[async_trait]
        impl SealedToolPipeline for Refusing {
            async fn invoke(
                &self,
                _: &SealEnvelope,
                _: Option<&Value>,
            ) -> Result<Value, SealSessionError> {
                use crate::application::refusal_cause::refused;
                refused(RefusalCause::Conflict, "it is taken".to_string());
                Ok(json!({ "tool": APPLY, "error": self.0 }))
            }
        }
        for (sentence, status) in [("it is taken", 409), ("the store went away", 500)] {
            let response = run_sealed(&Refusing(sentence), sealed(json!({}))).await;
            assert_eq!(response.status().as_u16(), status, "{sentence}");
        }
    }

    async fn answered(answer: Value) -> (u16, Value) {
        let pipeline = Pipeline::answering(Ok(answer));
        let response = run_sealed(&pipeline, sealed(json!({ "name": "web" }))).await;
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// A failure the tool gives no cause for is the server's, never the
    /// caller's.
    #[tokio::test]
    async fn a_tools_refusal_with_no_known_cause_answers_500() {
        let (status, body) =
            answered(json!({ "tool": APPLY, "error": "the store went away" })).await;
        assert_eq!(status, 500, "{body}");
        assert_eq!(
            body,
            json!({ "status": 500, "code": "internal", "message": "the store went away" })
        );
    }

    #[tokio::test]
    async fn a_call_its_person_always_denies_answers_403() {
        let (status, body) =
            answered(json!({ "status": "auto_denied", "approval_id": "card-1" })).await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["code"], "forbidden", "{body}");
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
