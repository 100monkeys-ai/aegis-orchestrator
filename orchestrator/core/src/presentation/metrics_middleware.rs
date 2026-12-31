// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Metrics Middleware
//!
//! Axum and gRPC middleware for tracking request metrics (ADR-058).
//! Tracks request counts and duration with method, route template, and status code labels.

use axum::{
    extract::MatchedPath,
    http::{Method, Request, Response},
    middleware::Next,
    response::Response as AxumResponse,
};
use futures::future::BoxFuture;
use std::task::{Context, Poll};
use std::time::Instant;
use tower::{Layer, Service};

fn normalize_grpc_method(path: &str) -> String {
    path.trim_matches('/').replace('/', ".").replace(':', "_")
}

/// The `path_template` of a request no route matched, and the `method` of a
/// gRPC call to a method the server does not have. Every such request shares
/// this one series, whatever its path, so a scanner walking random paths
/// cannot grow the label set.
pub const UNMATCHED_ROUTE: &str = "unmatched";

/// The `grpc-status` of a method the server does not have.
const GRPC_UNIMPLEMENTED: &str = "12";

/// The `method` label: the method's name for the methods RFC 9110 and
/// RFC 5789 define, `OTHER` for any extension method a client chose.
fn method_label(method: &Method) -> &'static str {
    match method.as_str() {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "CONNECT" => "CONNECT",
        "OPTIONS" => "OPTIONS",
        "TRACE" => "TRACE",
        "PATCH" => "PATCH",
        _ => "OTHER",
    }
}

/// Axum middleware that counts and times every HTTP request (ADR-058).
///
/// - `aegis_http_requests_total`: counter
/// - `aegis_http_request_duration_seconds`: histogram
///
/// Both carry `method`, `path_template` (the matched route template, such
/// as `/v1/executions/{execution_id}`, never the request's path, or
/// [`UNMATCHED_ROUTE`]) and `status_code`. Mount it with `Router::layer`
/// after every route and every other layer, so it is outermost on each
/// route and on the fallback; the matched path is set before any route
/// layer runs. The duration ends when the response head is ready, so a
/// streamed body's (SSE) lifetime is not in it.
pub async fn metrics_middleware(req: Request<axum::body::Body>, next: Next) -> AxumResponse {
    let start = Instant::now();
    let method = method_label(req.method());
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map_or(UNMATCHED_ROUTE, |mp| mp.as_str())
        .to_string();

    let response = next.run(req).await;

    let latency = start.elapsed().as_secs_f64();
    let status = response.status().as_u16().to_string();

    metrics::counter!(
        "aegis_http_requests_total",
        "method" => method,
        "path_template" => path.clone(),
        "status_code" => status.clone()
    )
    .increment(1);

    metrics::histogram!(
        "aegis_http_request_duration_seconds",
        "method" => method,
        "path_template" => path,
        "status_code" => status
    )
    .record(latency);

    response
}

/// Tower layer for tracking gRPC metrics.
#[derive(Clone)]
pub struct GrpcMetricsLayer;

impl<S> Layer<S> for GrpcMetricsLayer {
    type Service = GrpcMetricsService<S>;

    fn layer(&self, service: S) -> Self::Service {
        GrpcMetricsService { service }
    }
}

/// Tower service for tracking gRPC metrics.
#[derive(Clone)]
pub struct GrpcMetricsService<S> {
    service: S,
}

impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for GrpcMetricsService<S>
where
    S: Service<Request<ReqBody>, Response = Response<ResBody>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    ReqBody: Send + 'static,
    ResBody: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&mut self, req: Request<ReqBody>) -> Self::Future {
        let start = Instant::now();
        let method = normalize_grpc_method(req.uri().path());

        let mut next_service = self.service.clone();
        Box::pin(async move {
            let response = next_service.call(req).await?;

            let latency = start.elapsed().as_secs_f64();

            // In gRPC, the status is often in the headers (for errors) or trailers.
            // For simplicity in this middleware, we check headers.
            let grpc_status = response
                .headers()
                .get("grpc-status")
                .and_then(|s| s.to_str().ok())
                .unwrap_or("0") // Default to 0 (OK) if not present in headers
                .to_string();
            let method = if grpc_status == GRPC_UNIMPLEMENTED {
                UNMATCHED_ROUTE.to_string()
            } else {
                method
            };

            metrics::counter!(
                "aegis_grpc_requests_total",
                "method" => method.clone(),
                "code" => grpc_status
            )
            .increment(1);

            metrics::histogram!(
                "aegis_grpc_request_duration_seconds",
                "method" => method
            )
            .record(latency);

            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{metrics_middleware, GrpcMetricsLayer};
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::get;
    use axum::{middleware, Router};
    use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
    use std::collections::BTreeMap;
    use tower::{Layer, ServiceExt};

    /// Send `requests` through a router carrying the HTTP metrics layer and
    /// return the Prometheus scrape it leaves behind. The recorder is local to
    /// this thread, so concurrent tests cannot write into it.
    async fn scrape_after(requests: &[(&str, &str)]) -> String {
        let recorder = PrometheusBuilder::new()
            .set_buckets_for_metric(
                Matcher::Suffix("_duration_seconds".to_string()),
                &[0.005, 0.1, 1.0],
            )
            .unwrap()
            .build_recorder();
        let handle = recorder.handle();
        let _local = metrics::set_default_local_recorder(&recorder);
        let app = Router::new()
            .route("/v1/executions/{execution_id}", get(|| async { "ok" }))
            .layer(middleware::from_fn(metrics_middleware));
        for (method, uri) in requests {
            let request = Request::builder()
                .method(*method)
                .uri(*uri)
                .body(Body::empty())
                .unwrap();
            app.clone().oneshot(request).await.unwrap();
        }
        handle.render()
    }

    /// The value of the sample `name` whose label set is exactly `labels`.
    fn sample(scrape: &str, name: &str, labels: &[(&str, &str)]) -> Option<f64> {
        let want: BTreeMap<String, String> = labels
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        scrape.lines().find_map(|line| {
            let rest = line.strip_prefix(name)?.strip_prefix('{')?;
            let (set, value) = rest.split_once("} ")?;
            let got: BTreeMap<String, String> = set
                .split(',')
                .filter_map(|pair| pair.split_once('='))
                .map(|(k, v)| (k.to_string(), v.trim_matches('"').to_string()))
                .collect();
            (got == want).then(|| value.trim().parse().ok())?
        })
    }

    #[tokio::test]
    async fn a_matched_request_is_counted_and_timed_under_its_route_template() {
        let scrape = scrape_after(&[("GET", "/v1/executions/0b1e-secret-ish")]).await;
        let labels = [
            ("method", "GET"),
            ("path_template", "/v1/executions/{execution_id}"),
            ("status_code", "200"),
        ];
        assert_eq!(
            sample(&scrape, "aegis_http_requests_total", &labels),
            Some(1.0),
            "no request counter under the route template:\n{scrape}"
        );
        assert_eq!(
            sample(
                &scrape,
                "aegis_http_request_duration_seconds_count",
                &labels
            ),
            Some(1.0),
            "no duration histogram under method, route template and status:\n{scrape}"
        );
        assert!(
            !scrape.contains("0b1e-secret-ish"),
            "the raw request path reached a label:\n{scrape}"
        );
    }

    #[tokio::test]
    async fn every_unmatched_request_shares_one_unmatched_series() {
        let scrape = scrape_after(&[
            ("GET", "/nope/1"),
            ("GET", "/nope/2"),
            ("GET", "/wp-login.php"),
        ])
        .await;
        let labels = [
            ("method", "GET"),
            ("path_template", "unmatched"),
            ("status_code", "404"),
        ];
        assert_eq!(
            sample(&scrape, "aegis_http_requests_total", &labels),
            Some(3.0),
            "unmatched requests are not counted under one `unmatched` series:\n{scrape}"
        );
        assert_eq!(
            sample(
                &scrape,
                "aegis_http_request_duration_seconds_count",
                &labels
            ),
            Some(3.0),
            "unmatched requests are not timed under one `unmatched` series:\n{scrape}"
        );
        assert!(
            !scrape.contains("nope") && !scrape.contains("wp-login"),
            "an unmatched path reached a label:\n{scrape}"
        );
    }

    /// tonic answers a method it does not have with `UNIMPLEMENTED` in the
    /// headers.
    #[tokio::test]
    async fn every_unknown_grpc_method_shares_one_unmatched_series() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let _local = metrics::set_default_local_recorder(&recorder);
        let server = GrpcMetricsLayer.layer(tower::service_fn(|req: Request<Body>| async move {
            let status = match req.uri().path() {
                "/aegis.Runtime/Execute" => "0",
                _ => "12",
            };
            Ok::<_, std::convert::Infallible>(
                axum::http::Response::builder()
                    .header("grpc-status", status)
                    .body(Body::empty())
                    .unwrap(),
            )
        }));
        for path in ["/aegis.Runtime/Execute", "/nope.A/One", "/nope.B/Two"] {
            let request = Request::builder().uri(path).body(Body::empty()).unwrap();
            server.clone().oneshot(request).await.unwrap();
        }

        let scrape = handle.render();
        let calls = |method, code| {
            let labels = [("method", method), ("code", code)];
            sample(&scrape, "aegis_grpc_requests_total", &labels)
        };
        assert_eq!(calls("aegis.Runtime.Execute", "0"), Some(1.0), "{scrape}");
        assert_eq!(calls("unmatched", "12"), Some(2.0), "{scrape}");
        assert!(!scrape.contains("nope"), "{scrape}");
    }

    #[tokio::test]
    async fn an_extension_method_is_labelled_other() {
        let scrape =
            scrape_after(&[("PURGE", "/v1/executions/1"), ("BREW", "/v1/executions/2")]).await;
        assert!(
            !scrape.contains("PURGE") && !scrape.contains("BREW"),
            "a client-chosen method reached a label:\n{scrape}"
        );
        assert_eq!(
            sample(
                &scrape,
                "aegis_http_requests_total",
                &[
                    ("method", "OTHER"),
                    ("path_template", "/v1/executions/{execution_id}"),
                    ("status_code", "405"),
                ]
            ),
            Some(2.0),
            "extension methods are not folded into `OTHER`:\n{scrape}"
        );
    }
}
