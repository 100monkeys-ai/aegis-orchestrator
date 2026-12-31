// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! How request bodies arrive (`spec.request_bodies`).
//!
//! Every request body has to be complete within a time. One larger than a
//! small size needs a place while it arrives, and there are only so many:
//! some for senders from outside, some for our own network, and in both a
//! limit for one address, so that nobody takes every place. Runs may all call
//! from one address, so they have places of their own: a run is known by the
//! token it was launched with, and its customer has a limit.
//!
//! The time and the place begin when a handler first reads the body, and end
//! when the body is complete: a request refused by its headers takes no
//! place, and a handler that works for long holds none.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use aegis_orchestrator_core::application::dispatch_capability::{
    DispatchCapabilities, DISPATCH_TOKEN_HEADER,
};
use aegis_orchestrator_core::domain::client_address::{
    canonical, counted_as, trusted_client_address, Cidr,
};
use aegis_orchestrator_core::domain::node_config::RequestBodyLimits;
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use axum::body::{Body, HttpBody};
use axum::extract::{ConnectInfo, MatchedPath, Request, State};
use axum::http::{header, request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures::StreamExt;
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::time::{timeout_at, Instant};

/// The routes that limit their own bodies: the uploads of files.
const WITH_THEIR_OWN_LIMITS: [&str; 2] = [
    "/v1/volumes/{id}/files/upload",
    "/v1/volumes/{id}/files/upload/pieces",
];

/// Whose body it is, as far as places go.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Sender {
    /// A customer, for a run that shows its live token.
    Run(TenantId),
    /// An address our proxy names, or a public one that calls directly. An
    /// IPv6 address stands for its /64, which one sender has whole.
    Outside(IpAddr),
    /// An address of our own network, or our proxy when it names none.
    Inside(IpAddr),
}

#[derive(Default)]
struct Taken {
    runs: usize,
    outside: usize,
    inside: usize,
    of_one: HashMap<Sender, usize>,
}

impl Taken {
    fn side(&mut self, sender: &Sender) -> &mut usize {
        match sender {
            Sender::Run(_) => &mut self.runs,
            Sender::Outside(_) => &mut self.outside,
            Sender::Inside(_) => &mut self.inside,
        }
    }
}

/// The places for large request bodies.
pub(crate) struct BodyPlaces {
    limits: RequestBodyLimits,
    /// The peers whose `CF-Connecting-IP` is believed.
    trusted: Arc<Vec<Cidr>>,
    taken: Mutex<Taken>,
    freed: Notify,
}

/// A place, given back when it is dropped.
struct Place {
    places: Arc<BodyPlaces>,
    sender: Sender,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut taken = self.places.taken.lock();
        *taken.side(&self.sender) -= 1;
        if let Some(of_one) = taken.of_one.get_mut(&self.sender) {
            *of_one -= 1;
            if *of_one == 0 {
                taken.of_one.remove(&self.sender);
            }
        }
        drop(taken);
        self.places.freed.notify_waiters();
    }
}

impl BodyPlaces {
    pub(crate) fn new(limits: RequestBodyLimits, trusted: Arc<Vec<Cidr>>) -> Self {
        Self {
            limits,
            trusted,
            taken: Mutex::default(),
            freed: Notify::new(),
        }
    }

    fn sender(&self, request: &Request) -> Sender {
        let token = request.headers().get(DISPATCH_TOKEN_HEADER);
        let token = token.and_then(|token| token.to_str().ok());
        let runs = DispatchCapabilities::global();
        if let Some(customer) = token.and_then(|token| runs.customer_of(token)) {
            return Sender::Run(customer);
        }
        let peer = request.extensions().get::<ConnectInfo<SocketAddr>>();
        let peer = peer.map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |peer| {
            canonical(peer.0.ip())
        });
        let named = request.headers().get("cf-connecting-ip");
        let named = named.and_then(|value| value.to_str().ok());
        let address = trusted_client_address(peer, named, &self.trusted);
        if address == peer && is_ours(peer) {
            Sender::Inside(peer)
        } else {
            Sender::Outside(counted_as(address))
        }
    }

    fn try_take(self: &Arc<Self>, sender: Sender) -> Option<Place> {
        let limits = &self.limits;
        let (places, for_one) = match sender {
            Sender::Run(_) => (limits.places_for_runs, limits.places_per_customer),
            Sender::Outside(_) => (limits.places_outside, limits.places_per_address),
            Sender::Inside(_) => (limits.places_inside, limits.places_per_inside_address),
        };
        let mut taken = self.taken.lock();
        let of_one = taken.of_one.get(&sender).copied().unwrap_or(0);
        if of_one >= for_one || *taken.side(&sender) >= places {
            return None;
        }
        *taken.side(&sender) += 1;
        taken.of_one.insert(sender.clone(), of_one + 1);
        Some(Place {
            places: self.clone(),
            sender,
        })
    }

    /// A place for `sender`, or `None` when none became free in time.
    async fn take(self: &Arc<Self>, sender: &Sender) -> Option<Place> {
        let until = Instant::now() + Duration::from_secs(self.limits.place_wait_secs);
        loop {
            // Listening before it looks, so no freed place is missed.
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            if let Some(place) = self.try_take(sender.clone()) {
                return Some(place);
            }
            if timeout_at(until, freed).await.is_err() {
                return None;
            }
        }
    }
}

/// An address of a private network or of this machine.
fn is_ours(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            let is_local = first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80;
            is_local || v6.is_loopback() || v6.is_unspecified()
        }
    }
}

/// Why a body was not read to its end.
#[derive(Debug, Clone, Copy)]
enum Refusal {
    NoPlace,
    TooSlow,
}

impl Refusal {
    fn answer(self, limits: &RequestBodyLimits) -> Response {
        match self {
            Refusal::NoPlace => (
                StatusCode::TOO_MANY_REQUESTS,
                [(
                    header::RETRY_AFTER,
                    limits.place_wait_secs.max(1).to_string(),
                )],
                Json(serde_json::json!({
                    "error": "too_many_large_requests",
                    "message": "Too many large requests are arriving right now. Try again in a \
                                few seconds.",
                })),
            )
                .into_response(),
            Refusal::TooSlow => (
                StatusCode::REQUEST_TIMEOUT,
                Json(serde_json::json!({
                    "error": "request_body_timeout",
                    "message": "The request body did not arrive in time. Send it again.",
                })),
            )
                .into_response(),
        }
    }
}

/// Which webhook `parts` delivers, for the log: its path, and its event and
/// delivery as its sender names them. Not every sender delivers a refused
/// one again, and a person can only ask for one they can find.
fn webhook_delivery(parts: &request::Parts) -> Option<String> {
    let path = parts.uri.path();
    if !path.starts_with("/v1/webhooks/") {
        return None;
    }
    let short = |text: &str| text.chars().take(100).collect::<String>();
    let first_of = |names: [&str; 3]| {
        let value = names.iter().find_map(|name| parts.headers.get(*name));
        short(value.and_then(|value| value.to_str().ok()).unwrap_or(""))
    };
    let event = first_of(["x-github-event", "x-gitlab-event", "x-event-key"]);
    let delivery = first_of([
        "x-github-delivery",
        "x-gitlab-event-uuid",
        "x-request-uuid",
    ]);
    Some(format!(
        "{} event={event:?} delivery={delivery:?}",
        short(path)
    ))
}

/// The layer every route sits behind.
pub(crate) async fn hold_large_bodies(
    State(places): State<Arc<BodyPlaces>>,
    request: Request,
    next: Next,
) -> Response {
    let route = request.extensions().get::<MatchedPath>().cloned();
    let route = route.as_ref().map_or("", MatchedPath::as_str);
    if request.body().is_end_stream() || WITH_THEIR_OWN_LIMITS.contains(&route) {
        return next.run(request).await;
    }
    let sender = places.sender(&request);
    let refused = Arc::new(OnceLock::new());
    let (parts, body) = request.into_parts();
    let webhook = webhook_delivery(&parts);
    let length = parts.headers.get(header::CONTENT_LENGTH);
    let length = length.and_then(|length| length.to_str().ok()?.parse().ok());
    let body = arriving(
        body,
        length.unwrap_or(0),
        places.clone(),
        sender.clone(),
        refused.clone(),
    );
    let answer = next.run(Request::from_parts(parts, body)).await;
    // The handler answered a body that broke off; its sender is told why.
    match refused.get() {
        Some(refusal) => {
            tracing::warn!(
                route,
                ?sender,
                ?refusal,
                webhook,
                "a request body was not taken"
            );
            refusal.answer(&places.limits)
        }
        None => answer,
    }
}

/// `body`, whose headers say it is `length` long (0: they do not), as its
/// handler reads it.
fn arriving(
    body: Body,
    length: u64,
    places: Arc<BodyPlaces>,
    sender: Sender,
    refused: Arc<OnceLock<Refusal>>,
) -> Body {
    let broken_off = || axum::Error::new(std::io::Error::other("the request body broke off"));
    Body::from_stream(async_stream::stream! {
        let limits = &places.limits;
        let mut until = Instant::now() + Duration::from_secs(limits.complete_within_secs);
        let mut pieces = body.into_data_stream();
        let mut arrived = 0_u64;
        let mut place = None;
        loop {
            if place.is_none() && length.max(arrived) > limits.without_place_bytes {
                let asked = Instant::now();
                place = places.take(&sender).await;
                if place.is_none() {
                    let _ = refused.set(Refusal::NoPlace);
                    yield Err(broken_off());
                    break;
                }
                // The wait was ours, not the sender's.
                until += asked.elapsed();
            }
            let Ok(piece) = timeout_at(until, pieces.next()).await else {
                let _ = refused.set(Refusal::TooSlow);
                yield Err(broken_off());
                break;
            };
            let Some(piece) = piece else { break };
            arrived += piece.as_ref().map_or(0, |piece| piece.len() as u64);
            let failed = piece.is_err();
            yield piece;
            if failed {
                break;
            }
        }
    })
}

#[cfg(test)]
#[path = "body_places_tests.rs"]
mod tests;
