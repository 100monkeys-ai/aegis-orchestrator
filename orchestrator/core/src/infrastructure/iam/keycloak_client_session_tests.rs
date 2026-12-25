// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether Keycloak holds a session of a person with a client: asked of the
//! person's own sessions, then of their offline sessions of that client. A
//! session it holds is kept for a short while; any other answer is asked
//! again. While Keycloak does not answer at all, a session it held within the
//! last half hour stays held, until the token's own end.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use metrics_exporter_prometheus::PrometheusBuilder;
use serde_json::json;

use super::{KeycloakAdminClient, KeycloakAdminConfig};
use crate::domain::secrets::SensitiveString;

const REALM: &str = "zaru-consumer";
const PERSON: &str = "11111111-1111-4111-8111-111111111111";
const OTHER_PERSON: &str = "22222222-2222-4222-8222-222222222222";
const CLIENT: &str = "6a1f2c3d-0000-4000-8000-00000000c11e";
const OTHER_CLIENT: &str = "6a1f2c3d-0000-4000-8000-00000000c22e";
const ONLINE: &str = "online-session";
const OFFLINE: &str = "offline-session";

/// Keycloak's admin API: `PERSON` has one online and one offline session,
/// each with `CLIENT` alone. `paths` holds what was asked under the realm.
#[derive(Default)]
struct Double {
    paths: Mutex<Vec<String>>,
    mode: Mutex<Mode>,
}

#[derive(Default, Clone, Copy, Debug)]
enum Mode {
    #[default]
    Answers,
    /// Every admin request is answered with this status.
    Status(u16),
    /// Every admin request is answered 200 with something that is no list.
    NoList,
    /// Every admin request waits longer than the client does.
    Hangs,
    /// The person has no session left.
    SignedOut,
}

impl Double {
    fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }
}

/// The end of a token that has time left.
fn later() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::minutes(20)
}

fn session(id: &str) -> serde_json::Value {
    json!([{"id": id, "userId": PERSON, "clients": {"internal-1": CLIENT}}])
}

async fn answer(State(double): State<Arc<Double>>, uri: Uri) -> Response {
    if uri.path().ends_with("/protocol/openid-connect/token") {
        return axum::Json(json!({"access_token": "t", "expires_in": 300})).into_response();
    }
    let asked = uri.to_string();
    let asked = asked
        .strip_prefix(&format!("/admin/realms/{REALM}"))
        .unwrap_or(&asked)
        .to_string();
    double.paths.lock().unwrap().push(asked.clone());
    let mode = *double.mode.lock().unwrap();
    match mode {
        Mode::Answers => {}
        Mode::Status(status) => return StatusCode::from_u16(status).unwrap().into_response(),
        Mode::NoList => return axum::Json(json!({"error": "odd"})).into_response(),
        Mode::Hangs => tokio::time::sleep(Duration::from_secs(5)).await,
        Mode::SignedOut if asked.contains("sessions") => {
            return axum::Json(json!([])).into_response()
        }
        Mode::SignedOut => {}
    }
    let body = if asked == format!("/users/{PERSON}/sessions") {
        session(ONLINE)
    } else if asked == format!("/users/{OTHER_PERSON}/sessions") {
        json!([])
    } else if asked == format!("/clients?clientId={CLIENT}") {
        json!([{"id": "internal-1", "clientId": CLIENT}])
    } else if asked == format!("/clients?clientId={OTHER_CLIENT}") {
        json!([{"id": "internal-2", "clientId": OTHER_CLIENT}])
    } else if asked == format!("/users/{PERSON}/offline-sessions/internal-1") {
        session(OFFLINE)
    } else if asked.contains("/offline-sessions/") || asked.starts_with("/clients?") {
        json!([])
    } else {
        return StatusCode::NOT_FOUND.into_response();
    };
    axum::Json(body).into_response()
}

async fn keycloak() -> (KeycloakAdminClient, Arc<Double>) {
    let double = Arc::new(Double::default());
    let app = axum::Router::new()
        .fallback(answer)
        .with_state(double.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = KeycloakAdminClient::new(KeycloakAdminConfig {
        host: format!("http://{addr}"),
        admin_username: "admin".to_string(),
        admin_password: SensitiveString::new("admin-password"),
    });
    (client, double)
}

fn asked(double: &Double) -> Vec<String> {
    std::mem::take(&mut *double.paths.lock().unwrap())
}

#[tokio::test]
async fn a_persons_online_and_offline_sessions_with_the_client_are_held() {
    let (kc, double) = keycloak().await;
    assert!(kc
        .holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
        .await
        .unwrap());
    assert_eq!(
        asked(&double),
        [format!("/users/{PERSON}/sessions")],
        "an online session takes one request"
    );
    assert!(kc
        .holds_client_session(REALM, PERSON, CLIENT, OFFLINE, later())
        .await
        .unwrap());
    assert_eq!(
        asked(&double),
        [
            format!("/users/{PERSON}/sessions"),
            format!("/clients?clientId={CLIENT}"),
            format!("/users/{PERSON}/offline-sessions/internal-1"),
        ],
        "an offline session takes three"
    );
}

#[tokio::test]
async fn a_session_of_another_person_client_or_id_is_not_held() {
    let (kc, _double) = keycloak().await;
    for (person, client, session) in [
        (OTHER_PERSON, CLIENT, ONLINE),
        (OTHER_PERSON, CLIENT, OFFLINE),
        (PERSON, OTHER_CLIENT, ONLINE),
        (PERSON, OTHER_CLIENT, OFFLINE),
        (PERSON, "no-such-client", ONLINE),
        (PERSON, CLIENT, "no-such-session"),
        (PERSON, CLIENT, ""),
        ("33333333-3333-4333-8333-333333333333", CLIENT, ONLINE),
    ] {
        assert!(
            !kc.holds_client_session(REALM, person, client, session, later())
                .await
                .unwrap(),
            "{person} {client} {session}"
        );
    }
}

#[tokio::test]
async fn a_person_who_is_no_keycloak_user_id_is_not_asked_about() {
    let (kc, double) = keycloak().await;
    for person in ["", "..", "someone/sessions", "a?b=c"] {
        assert!(!kc
            .holds_client_session(REALM, person, CLIENT, ONLINE, later())
            .await
            .unwrap());
    }
    assert!(asked(&double).is_empty());
}

#[tokio::test]
async fn a_held_session_is_kept_a_while_and_no_other_answer_is() {
    let (mut kc, double) = keycloak().await;
    for _ in 0..2 {
        assert!(kc
            .holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
            .await
            .unwrap());
    }
    assert_eq!(asked(&double).len(), 1, "asked once");

    for _ in 0..2 {
        assert!(!kc
            .holds_client_session(REALM, OTHER_PERSON, CLIENT, ONLINE, later())
            .await
            .unwrap());
    }
    assert_eq!(asked(&double).len(), 6, "not held: asked again each time");

    kc.client_session_kept = Duration::ZERO;
    assert!(kc
        .holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
        .await
        .unwrap());
    assert_eq!(asked(&double).len(), 1, "asked again once its time is up");
}

#[tokio::test]
async fn a_session_never_held_is_not_taken_as_held_while_keycloak_is_away() {
    let (kc, double) = keycloak().await;
    double.set(Mode::Status(503));
    kc.holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
        .await
        .expect_err("no answer is no session");
    double.set(Mode::Answers);
    assert!(kc
        .holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
        .await
        .unwrap());
}

/// A client whose Keycloak held `ONLINE` a moment ago and is asked again on
/// every call.
async fn held_once() -> (KeycloakAdminClient, Arc<Double>) {
    let (mut kc, double) = keycloak().await;
    kc.client_session_kept = Duration::ZERO;
    kc.client_session_wait = Duration::from_millis(200);
    assert!(kc
        .holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
        .await
        .unwrap());
    (kc, double)
}

#[tokio::test]
async fn a_session_held_before_stays_held_while_keycloak_does_not_answer_and_is_counted() {
    let recorder = PrometheusBuilder::new().build_recorder();
    let rendered = recorder.handle();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let (mut kc, double) = held_once().await;
    for mode in [Mode::Status(500), Mode::Status(503), Mode::Hangs] {
        double.set(mode);
        assert!(
            kc.holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
                .await
                .unwrap(),
            "{mode:?}"
        );
    }
    // Nothing listens there: the connection is refused.
    kc.config.host = "http://127.0.0.1:1".to_string();
    assert!(kc
        .holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
        .await
        .unwrap());
    let text = rendered.render();
    assert!(
        text.contains("aegis_connection_session_carried_total 4"),
        "each such answer is counted: {text}"
    );
}

#[tokio::test]
async fn only_the_same_person_client_and_session_stay_held() {
    let (kc, double) = held_once().await;
    double.set(Mode::Status(503));
    for (person, client, session) in [
        (OTHER_PERSON, CLIENT, ONLINE),
        (PERSON, OTHER_CLIENT, ONLINE),
        (PERSON, CLIENT, OFFLINE),
    ] {
        kc.holds_client_session(REALM, person, client, session, later())
            .await
            .expect_err("never held");
    }
}

#[tokio::test]
async fn an_answer_that_is_not_understood_is_never_taken_as_held() {
    for mode in [
        Mode::Status(400),
        Mode::Status(401),
        Mode::Status(403),
        Mode::Status(429),
        Mode::NoList,
    ] {
        let (kc, double) = held_once().await;
        double.set(mode);
        let answer = kc
            .holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
            .await;
        assert!(answer.is_err(), "{mode:?}: {answer:?}");
    }
}

#[tokio::test]
async fn a_no_ends_the_earlier_yes_at_once() {
    let (kc, double) = held_once().await;
    double.set(Mode::Status(503));
    assert!(kc
        .holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
        .await
        .unwrap());
    // Keycloak is back, and the person has signed out meanwhile.
    double.set(Mode::SignedOut);
    assert!(!kc
        .holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
        .await
        .unwrap());
    // Away once more: the session stays out.
    double.set(Mode::Status(503));
    kc.holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
        .await
        .expect_err("the earlier yes is gone");
}

#[tokio::test]
async fn an_earlier_yes_does_not_outlive_its_half_hour_or_the_token() {
    let (mut kc, double) = held_once().await;
    double.set(Mode::Status(503));
    kc.holds_client_session(REALM, PERSON, CLIENT, ONLINE, Utc::now())
        .await
        .expect_err("the token has ended");
    assert_eq!(
        super::CLIENT_SESSION_CARRIED,
        Duration::from_secs(30 * 60),
        "half an hour"
    );
    kc.client_session_carried = Duration::ZERO;
    kc.holds_client_session(REALM, PERSON, CLIENT, ONLINE, later())
        .await
        .expect_err("held too long ago");
}
