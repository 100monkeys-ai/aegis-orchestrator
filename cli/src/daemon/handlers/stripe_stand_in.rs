// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The one stand-in for Stripe in this crate's tests.
//!
//! A loopback server the real client talks to, so a test sees the request as
//! Stripe would. A test says what Stripe answers to each call ([`Answer`]):
//! at once, late, with a refusal, or doing what was asked and losing the
//! answer. A call the test did not provide for is answered 404.
//!
//! It keeps Stripe's rule for a repeated request
//! (<https://docs.stripe.com/api/idempotent_requests>): a `POST` with an
//! `Idempotency-Key` seen before gets the saved answer and is not done again,
//! and another request under the same key is an error.
//!
//! The objects have the fields Stripe's API reference gives them, cut down to
//! those the client needs to read them.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aegis_orchestrator_core::infrastructure::cluster::cluster_tls::choose_tls_provider;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::response::Response;
use axum::Router;
use serde_json::{json, Value};

/// One request, as it arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Call {
    /// The method and the path: `POST /v1/subscriptions/sub_1`.
    pub(crate) call: String,
    /// The parameters of its query or its form, decoded.
    pub(crate) sent: BTreeMap<String, String>,
    pub(crate) key: Option<String>,
}

impl Call {
    /// A request that carries no `Idempotency-Key`.
    pub(crate) fn of(call: &str, sent: &[(&str, &str)]) -> Self {
        Self {
            call: call.to_string(),
            sent: sent
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            key: None,
        }
    }
}

/// What Stripe answers to one request.
#[derive(Debug, Clone)]
pub(crate) struct Answer {
    status: u16,
    body: Value,
    after: Duration,
    lost: bool,
}

impl Answer {
    pub(crate) fn ok(body: Value) -> Self {
        Self {
            status: 200,
            body,
            after: Duration::ZERO,
            lost: false,
        }
    }

    /// Stripe's error object, e.g. `402, "card_error", "card_declined"`.
    pub(crate) fn refused(status: u16, kind: &str, code: &str) -> Self {
        let error = json!({"type": kind, "code": code, "message": format!("refused: {code}")});
        Self {
            status,
            ..Self::ok(json!({ "error": error }))
        }
    }

    /// A fault of Stripe's own: whether it did what was asked is unknown.
    pub(crate) fn fault() -> Self {
        let error = json!({"type": "api_error", "message": "An unknown error occurred"});
        Self {
            status: 500,
            ..Self::ok(json!({ "error": error }))
        }
    }

    /// Done at once, answered only after `after`.
    pub(crate) fn late(self, after: Duration) -> Self {
        Self { after, ..self }
    }

    /// Done, but the connection breaks before the answer arrives.
    pub(crate) fn lost(self) -> Self {
        Self { lost: true, ..self }
    }
}

#[derive(Default)]
struct Books {
    answers: HashMap<String, VecDeque<Answer>>,
    received: Vec<Call>,
    done: Vec<Call>,
    /// The answer saved for each key, with the request it was given for.
    saved: HashMap<String, (Call, Answer)>,
}

impl Books {
    fn answer(&mut self, call: Call) -> Answer {
        self.received.push(call.clone());
        let writes = !call.call.starts_with("GET ");
        let key = call.key.clone().filter(|_| call.call.starts_with("POST "));
        if let Some((first, answer)) = key.as_ref().and_then(|key| self.saved.get(key)) {
            if *first != call {
                return Answer::refused(400, "idempotency_error", "idempotency_key_in_use");
            }
            return Answer::ok(answer.body.clone()).with_status(answer.status);
        }
        let Some(answer) = self
            .answers
            .get_mut(&call.call)
            .and_then(VecDeque::pop_front)
        else {
            return Answer::refused(404, "invalid_request_error", "resource_missing");
        };
        if writes && answer.status == 200 {
            self.done.push(call.clone());
        }
        // Stripe does not save what it turned away for coming too fast.
        if let Some(key) = key.filter(|_| answer.status != 429) {
            self.saved.insert(key, (call, answer.clone()));
        }
        answer
    }
}

impl Answer {
    fn with_status(self, status: u16) -> Self {
        Self { status, ..self }
    }
}

pub(crate) struct StripeStandIn {
    /// The real client, whose Stripe is this one.
    pub(crate) client: stripe::Client,
    books: Arc<Mutex<Books>>,
}

impl StripeStandIn {
    pub(crate) async fn start() -> Self {
        let books = Arc::new(Mutex::new(Books::default()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the stand-in for Stripe");
        let address = listener.local_addr().expect("its address");
        let app = Router::new().fallback(serve).with_state(books.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        choose_tls_provider();
        let client = stripe::ClientBuilder::new("sk_test_stand_in")
            .url(format!("http://{address}"))
            .build()
            .expect("a client of the stand-in");
        Self { client, books }
    }

    /// Stripe's next answer to `call`, after those already given for it.
    pub(crate) fn answers(&self, call: &str, answer: Answer) -> &Self {
        let mut books = self.books.lock().unwrap();
        books
            .answers
            .entry(call.to_string())
            .or_default()
            .push_back(answer);
        drop(books);
        self
    }

    /// Every request that arrived, in order.
    pub(crate) fn received(&self) -> Vec<Call> {
        self.books.lock().unwrap().received.clone()
    }

    /// The writes Stripe did, in order: neither those it refused nor the
    /// repeats it recognised by their key.
    pub(crate) fn done(&self) -> Vec<Call> {
        self.books.lock().unwrap().done.clone()
    }
}

async fn serve(State(books): State<Arc<Mutex<Books>>>, request: Request) -> Response {
    let call = format!("{} {}", request.method(), request.uri().path());
    let query = request.uri().query().unwrap_or_default().to_string();
    let key = request
        .headers()
        .get("idempotency-key")
        .map(|key| key.to_str().expect("a readable key").to_string());
    let form = axum::body::to_bytes(request.into_body(), usize::MAX)
        .await
        .expect("read the request");
    let form = String::from_utf8(form.to_vec()).expect("a form is text");
    let sent = if form.is_empty() { query } else { form };
    let call = Call {
        call,
        sent: decoded(&sent),
        key,
    };
    let answer = books.lock().unwrap().answer(call);
    tokio::time::sleep(answer.after).await;
    if answer.lost {
        let broken = Err::<Bytes, _>(std::io::Error::other("the connection broke"));
        return Response::new(Body::from_stream(futures::stream::iter([broken])));
    }
    Response::builder()
        .status(answer.status)
        .header("content-type", "application/json")
        .body(Body::from(answer.body.to_string()))
        .expect("an answer")
}

fn decoded(form: &str) -> BTreeMap<String, String> {
    reqwest::Url::parse(&format!("http://stripe/?{form}"))
        .expect("a form")
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect()
}

// ── Stripe's objects ────────────────────────────────────────────────────────

/// `object` with the fields of `changes` in place of its own.
pub(crate) fn with(mut object: Value, changes: Value) -> Value {
    let fields = object.as_object_mut().expect("an object");
    fields.extend(changes.as_object().expect("fields").clone());
    object
}

pub(crate) fn list(data: Vec<Value>) -> Value {
    json!({"object": "list", "url": "/v1/list", "has_more": false, "data": data})
}

/// The product `name`, with an id made of it: `prod_zaru_business`.
pub(crate) fn product(name: &str) -> Value {
    json!({
        "id": format!("prod_{}", name.to_lowercase().replace(' ', "_")),
        "object": "product",
        "active": true,
        "created": 1_700_000_000,
        "default_price": null,
        "description": null,
        "images": [],
        "livemode": false,
        "marketing_features": [],
        "metadata": {},
        "name": name,
        "package_dimensions": null,
        "shippable": null,
        "statement_descriptor": null,
        "tax_code": null,
        "type": "service",
        "unit_label": null,
        "updated": 1_700_000_000,
        "url": null
    })
}

/// `price_base_pro_month` and the like, marked as the bootstrap script marks
/// the platform's prices.
pub(crate) fn price(kind: &str, tier: &str, interval: &str, cents: i64) -> Value {
    json!({
        "id": format!("price_{kind}_{tier}_{interval}"),
        "object": "price",
        "active": true,
        "billing_scheme": "per_unit",
        "created": 1_700_000_000,
        "currency": "usd",
        "livemode": false,
        "metadata": {"kind": kind, "tier": tier},
        "product": "prod_zaru",
        "recurring": {"interval": interval, "interval_count": 1, "usage_type": "licensed"},
        "type": "recurring",
        "unit_amount": cents
    })
}

/// The monthly prices the platform sells.
pub(crate) fn prices() -> Value {
    list(vec![
        price("base", "pro", "month", 2_900),
        price("base", "business", "month", 9_900),
        price("base", "enterprise", "month", 29_900),
        price("seat", "business", "month", 1_500),
        price("seat", "enterprise", "month", 2_500),
    ])
}

/// The end of the period each subscription here has paid for.
pub(crate) const PERIOD_END: i64 = 1_900_000_000;

/// A line of a subscription.
pub(crate) fn line(id: &str, price: Value, quantity: u64) -> Value {
    json!({
        "id": id,
        "object": "subscription_item",
        "created": 1_700_000_000,
        "current_period_end": PERIOD_END,
        "current_period_start": 1_897_000_000,
        "discounts": [],
        "metadata": {},
        "plan": {
            "id": "plan_zaru",
            "object": "plan",
            "active": true,
            "billing_scheme": "per_unit",
            "created": 1_700_000_000,
            "currency": "usd",
            "interval": "month",
            "interval_count": 1,
            "livemode": false,
            "usage_type": "licensed"
        },
        "price": price,
        "quantity": quantity,
        "subscription": "sub_1"
    })
}

/// The active subscription `sub_1` of `cus_1`.
pub(crate) fn subscription(lines: Vec<Value>) -> Value {
    json!({
        "id": "sub_1",
        "object": "subscription",
        "automatic_tax": {"enabled": false},
        "billing_cycle_anchor": 1_700_000_000,
        "billing_mode": {"type": "classic"},
        "cancel_at_period_end": false,
        "collection_method": "charge_automatically",
        "created": 1_700_000_000,
        "currency": "usd",
        "customer": "cus_1",
        "discounts": [],
        "invoice_settings": {"issuer": {"type": "self"}},
        "items": list(lines),
        "livemode": false,
        "metadata": {},
        "start_date": 1_700_000_000,
        "status": "active"
    })
}

pub(crate) fn customer(id: &str) -> Value {
    json!({"id": id, "object": "customer", "created": 1_700_000_000, "livemode": false})
}

pub(crate) fn checkout_session() -> Value {
    json!({
        "id": "cs_1",
        "object": "checkout.session",
        "automatic_tax": {"enabled": false},
        "created": 1_700_000_000,
        "custom_fields": [],
        "custom_text": {},
        "expires_at": 1_700_086_400,
        "livemode": false,
        "mode": "subscription",
        "payment_method_types": ["card"],
        "payment_status": "unpaid",
        "shipping_options": [],
        "url": "https://checkout.stripe.com/c/pay/cs_1"
    })
}

/// The schedule Stripe makes of `sub_1` as it stands: one phase, to the end
/// of the period.
pub(crate) fn schedule(price: &str) -> Value {
    json!({
        "id": "sub_sched_1",
        "object": "subscription_schedule",
        "billing_mode": {"type": "classic"},
        "created": 1_700_000_000,
        "customer": "cus_1",
        "default_settings": {
            "billing_cycle_anchor": "automatic",
            "invoice_settings": {"issuer": {"type": "self"}}
        },
        "end_behavior": "release",
        "livemode": false,
        "phases": [{
            "add_invoice_items": [],
            "currency": "usd",
            "discounts": [],
            "end_date": PERIOD_END,
            "items": [{"discounts": [], "plan": "plan_zaru", "price": price, "quantity": 1}],
            "proration_behavior": "create_prorations",
            "start_date": 1_897_000_000
        }],
        "status": "active"
    })
}

#[tokio::test]
async fn a_repeat_under_its_key_is_not_done_again_and_another_request_is_refused() {
    use stripe::{IdempotencyKey, RequestStrategy, StripeRequest};
    use stripe_core::customer::CreateCustomer;

    let stripe = StripeStandIn::start().await;
    stripe.answers("POST /v1/customers", Answer::ok(customer("cus_1")).lost());
    let create = |name: &str| {
        let key = IdempotencyKey::new("one-person").expect("a key");
        CreateCustomer::new()
            .name(name.to_string())
            .customize()
            .request_strategy(RequestStrategy::Idempotent(key))
            .send(&stripe.client)
    };

    assert!(create("Ada").await.is_err(), "the answer was lost");
    let repeated = create("Ada").await.expect("the saved answer");
    assert_eq!(repeated.id.as_str(), "cus_1");
    assert!(create("Bo").await.is_err(), "another request, the same key");
    assert_eq!(stripe.received().len(), 3);
    assert_eq!(stripe.done().len(), 1);
}
