// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::application::dispatch_capability::{
    DispatchCapabilities, DispatchGrant, DISPATCH_TOKEN_HEADER,
};
use aegis_orchestrator_core::domain::client_address::parse_trusted_proxies;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::node_config::RequestBodyLimits;
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request};
use axum::middleware::from_fn_with_state;
use axum::routing::post;
use axum::Router;
use futures::{stream, StreamExt};
use tokio::sync::Notify;

use super::{hold_large_bodies, webhook_delivery, BodyPlaces, Sender};

/// The sender every test request comes from.
const LOCAL: Sender = Sender::Inside(IpAddr::V4(Ipv4Addr::LOCALHOST));
/// More than a body may have without a place.
const LARGE: usize = 2048;

/// One place, and nobody waits for it.
fn one_place() -> RequestBodyLimits {
    RequestBodyLimits {
        without_place_bytes: 1024,
        places_inside: 1,
        places_per_inside_address: 1,
        place_wait_secs: 0,
        complete_within_secs: 30,
        ..RequestBodyLimits::default()
    }
}

struct Server {
    base: String,
    places: Arc<BodyPlaces>,
    /// Told when `/work` has read its body.
    working: Arc<Notify>,
}

async fn serve(limits: RequestBodyLimits) -> Server {
    async fn reads(body: Bytes) -> String {
        body.len().to_string()
    }
    let places = Arc::new(BodyPlaces::new(limits, Arc::default()));
    let working = Arc::new(Notify::new());
    let at_work = working.clone();
    let app = Router::new()
        .route("/read", post(reads))
        .route("/v1/volumes/{id}/files/upload", post(reads))
        .route(
            "/work",
            post(move |body: Bytes| async move {
                at_work.notify_one();
                tokio::time::sleep(Duration::from_secs(2)).await;
                body.len().to_string()
            }),
        )
        .layer(from_fn_with_state(places.clone(), hold_large_bodies));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = app.into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await });
    Server {
        base,
        places,
        working,
    }
}

impl Server {
    async fn send(&self, path: &str, body: reqwest::Body) -> reqwest::Response {
        reqwest::Client::new()
            .post(format!("{}{path}", self.base))
            .body(body)
            .send()
            .await
            .unwrap()
    }

    /// The status a call with a run's `token` is answered with.
    async fn send_as(&self, token: &str, body: reqwest::Body) -> u16 {
        let call = reqwest::Client::new()
            .post(format!("{}/read", self.base))
            .header(DISPATCH_TOKEN_HEADER, token)
            .body(body);
        call.send().await.unwrap().status().as_u16()
    }
}

/// A new run of `customer`, as this process launches one.
fn run_of(customer: &str) -> DispatchGrant {
    DispatchCapabilities::global().mint(ExecutionId::new(), TenantId::new(customer).unwrap())
}

fn zeros(len: usize) -> reqwest::Body {
    vec![0_u8; len].into()
}

/// `first`, then after `pause` the same again. It names no length.
fn in_two_parts(first: usize, pause: Duration) -> reqwest::Body {
    let parts = stream::iter([Duration::ZERO, pause]).then(move |wait| async move {
        tokio::time::sleep(wait).await;
        Ok::<_, std::io::Error>(vec![0_u8; first])
    });
    reqwest::Body::wrap_stream(parts)
}

async fn told(answer: reqwest::Response) -> (u16, String) {
    let status = answer.status().as_u16();
    let body: serde_json::Value = answer.json().await.unwrap();
    (status, body["error"].as_str().unwrap().to_string())
}

#[tokio::test]
async fn a_body_that_stops_arriving_is_ended() {
    let server = serve(RequestBodyLimits {
        complete_within_secs: 1,
        ..one_place()
    })
    .await;
    for first in [10, LARGE] {
        let body = in_two_parts(first, Duration::from_secs(60));
        let answer = told(server.send("/read", body).await).await;
        assert_eq!(answer, (408, "request_body_timeout".to_string()), "{first}");
    }
    assert_eq!(server.places.taken.lock().inside, 0);
}

/// Only the request's body is timed: what its handler does afterwards may
/// take longer, and holds no place.
#[tokio::test]
async fn a_long_answer_is_not_cut_and_holds_no_place() {
    let server = serve(RequestBodyLimits {
        complete_within_secs: 1,
        ..one_place()
    })
    .await;
    let look = async {
        server.working.notified().await;
        server.places.taken.lock().inside
    };
    let (answer, taken) = tokio::join!(server.send("/work", zeros(LARGE)), look);
    assert_eq!(answer.status(), 200);
    assert_eq!(answer.text().await.unwrap(), LARGE.to_string());
    assert_eq!(taken, 0);
}

#[tokio::test]
async fn a_large_body_without_a_place_is_refused_and_a_small_one_is_read() {
    let server = serve(one_place()).await;
    let place = server.places.try_take(LOCAL).expect("the one place");

    let large = server.send("/read", zeros(LARGE)).await;
    assert_eq!(large.headers()["retry-after"], "1");
    let refused = (429, "too_many_large_requests".to_string());
    assert_eq!(told(large).await, refused);

    // One that does not say how long it is, is counted as it arrives.
    let unsaid = in_two_parts(LARGE, Duration::ZERO);
    assert_eq!(told(server.send("/read", unsaid).await).await, refused);

    let small = server.send("/read", zeros(1024)).await;
    assert_eq!(small.status(), 200);

    drop(place);
    let large = server.send("/read", zeros(LARGE)).await;
    assert_eq!(large.status(), 200);
}

#[tokio::test]
async fn a_large_body_waits_for_a_place() {
    let server = serve(RequestBodyLimits {
        place_wait_secs: 10,
        ..one_place()
    })
    .await;
    let place = server.places.try_take(LOCAL).expect("the one place");
    let free_it = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        drop(place);
    };
    let (answer, ()) = tokio::join!(server.send("/read", zeros(LARGE)), free_it);
    assert_eq!(answer.status(), 200);
}

/// Runs may all call from one address, so a run is known by its token.
#[tokio::test]
async fn a_run_takes_its_customers_places_and_not_its_addresses() {
    let server = serve(RequestBodyLimits {
        places_for_runs: 2,
        places_per_customer: 1,
        ..one_place()
    })
    .await;
    let _address = server.places.try_take(LOCAL).expect("the one place");
    let (first, second, other) = (run_of("one"), run_of("one"), run_of("two"));
    assert_eq!(server.send_as(first.token(), zeros(LARGE)).await, 200);
    assert_eq!(server.send_as("guess", zeros(LARGE)).await, 429);

    let one = Sender::Run(TenantId::new("one").unwrap());
    let held = server.places.try_take(one).expect("the customer's place");
    assert_eq!(server.send_as(second.token(), zeros(LARGE)).await, 429);
    assert_eq!(server.send_as(other.token(), zeros(LARGE)).await, 200);
    drop(held);

    // The token of a run that ended is no run's.
    let ended = first.token().to_string();
    drop(first);
    assert_eq!(server.send_as(&ended, zeros(LARGE)).await, 429);
}

#[tokio::test]
async fn a_run_that_stops_sending_loses_its_customers_place() {
    let server = serve(RequestBodyLimits {
        complete_within_secs: 1,
        ..one_place()
    })
    .await;
    let run = run_of("one");
    let body = in_two_parts(LARGE, Duration::from_secs(60));
    assert_eq!(server.send_as(run.token(), body).await, 408);
    assert_eq!(server.places.taken.lock().runs, 0);
}

/// The upload of a file limits its own body.
#[tokio::test]
async fn an_upload_is_left_to_its_own_limits() {
    let server = serve(RequestBodyLimits {
        complete_within_secs: 1,
        ..one_place()
    })
    .await;
    let _place = server.places.try_take(LOCAL).expect("the one place");
    let body = in_two_parts(LARGE, Duration::from_secs(2));
    let answer = server.send("/v1/volumes/v-1/files/upload", body).await;
    assert_eq!(answer.status(), 200);
    assert_eq!(answer.text().await.unwrap(), (2 * LARGE).to_string());
}

#[test]
fn a_sender_is_known_by_an_address_it_cannot_choose() {
    let trusted = parse_trusted_proxies(&["10.89.1.254/32".to_string()]).unwrap();
    let places = BodyPlaces::new(RequestBodyLimits::default(), Arc::new(trusted));
    let sender = |peer: &str, header: Option<&str>| {
        let mut request = Request::new(Body::empty());
        let peer: IpAddr = peer.parse().unwrap();
        let peer = ConnectInfo(SocketAddr::new(peer, 4000));
        request.extensions_mut().insert(peer);
        if let Some(header) = header {
            let header = header.parse().unwrap();
            request.headers_mut().insert("cf-connecting-ip", header);
        }
        places.sender(&request)
    };
    let outside = |address: &str| Sender::Outside(address.parse().unwrap());
    let inside = |address: &str| Sender::Inside(address.parse().unwrap());

    // Our own proxy names the address.
    let named = sender("10.89.1.254", Some("203.0.113.9"));
    assert_eq!(named, outside("203.0.113.9"));
    assert_eq!(sender("10.89.1.254", None), inside("10.89.1.254"));
    // Anyone else's header is not read.
    let forged = sender("198.51.100.20", Some("203.0.113.9"));
    assert_eq!(forged, outside("198.51.100.20"));
    assert_eq!(
        sender("10.89.1.7", Some("203.0.113.9")),
        inside("10.89.1.7")
    );
    assert_eq!(sender("fd00::7", None), inside("fd00::7"));
    // One IPv6 network is one sender.
    let first = sender("10.89.1.254", Some("2001:db8:1:2::1"));
    assert_eq!(first, outside("2001:db8:1:2::"));
    assert_eq!(first, sender("10.89.1.254", Some("2001:db8:1:2:ffff::9")));
}

/// Not every sender delivers a refused webhook again, so the log names it.
#[test]
fn a_refused_webhook_is_named_in_the_log() {
    let named = |path: &str, headers: &[(&str, &str)]| {
        let mut request = Request::builder().uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        webhook_delivery(&request.body(Body::empty()).unwrap().into_parts().0)
    };
    let github = [("x-github-event", "push"), ("x-github-delivery", "d-1")];
    assert_eq!(
        named("/v1/webhooks/builds", &github).unwrap(),
        r#"/v1/webhooks/builds event="push" delivery="d-1""#
    );
    let bitbucket = [("x-event-key", "repo:push"), ("x-request-uuid", "d-2")];
    assert_eq!(
        named("/v1/webhooks/git", &bitbucket).unwrap(),
        r#"/v1/webhooks/git event="repo:push" delivery="d-2""#
    );
    let gitlab = [
        ("x-gitlab-event", "Push Hook"),
        ("x-gitlab-event-uuid", "d-3"),
    ];
    assert_eq!(
        named("/v1/webhooks/git", &gitlab).unwrap(),
        r#"/v1/webhooks/git event="Push Hook" delivery="d-3""#
    );
    assert_eq!(
        named("/v1/webhooks/git", &[]).unwrap(),
        r#"/v1/webhooks/git event="" delivery="""#
    );
    // Whoever sends a header does not write the log.
    let long = "d".repeat(4000);
    let long = named("/v1/webhooks/git", &[("x-github-delivery", long.as_str())]).unwrap();
    assert!(long.len() < 300, "{}", long.len());
    assert_eq!(named("/v1/agents", &github), None);
}

#[test]
fn no_sender_and_neither_side_takes_every_place() {
    let limits = RequestBodyLimits::default();
    let places = Arc::new(BodyPlaces::new(limits.clone(), Arc::default()));
    let address = |last: usize| IpAddr::V4(Ipv4Addr::new(203, 0, 113, last as u8));
    let mut held = Vec::new();
    for _ in 0..limits.places_per_address {
        held.push(places.try_take(Sender::Outside(address(1))).unwrap());
    }
    assert!(places.try_take(Sender::Outside(address(1))).is_none());

    let mut last = 1;
    while held.len() < limits.places_outside {
        last += 1;
        for _ in 0..limits.places_per_address {
            held.extend(places.try_take(Sender::Outside(address(last))));
        }
    }
    assert!(places.try_take(Sender::Outside(address(200))).is_none());
    assert!(places.try_take(LOCAL).is_some());

    // One customer's runs have a small part of the places for runs.
    let run = |customer: &str| Sender::Run(TenantId::new(customer).unwrap());
    for _ in 0..limits.places_per_customer {
        held.push(places.try_take(run("one")).unwrap());
    }
    assert!(places.try_take(run("one")).is_none());
    assert!(places.try_take(run("two")).is_some());
    assert!(limits.places_per_customer * 4 <= limits.places_for_runs);

    drop(held);
    assert_eq!(places.taken.lock().outside, 0);
    assert!(places.taken.lock().of_one.is_empty());
}
