// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A session acting in a team its person switched to, through the real
//! `ToolInvocationService` (ADR-111; ADR-081, Update of 2026-12-13;
//! aegis-architecture ITEM-346): each call reads whether the person is
//! still an active member of the team and whether the colony is suspended,
//! and is refused 403 `NOT_A_TEAM_MEMBER` or 402 `COLONY_SUSPENDED` when
//! not. The session's record is unchanged, so a later call reads the team
//! again. A session in a team with no person's switch into it (a user of
//! the team's own realm, a service account) has the colony's status alone
//! read at each call. An operator's session, and a session outside a team,
//! are not read.

use super::approval_gate_tests::{harness, security_context, Harness, USER};
use super::*;
use crate::application::request_context_cache::{TeamSessionAccess, TeamSessionRefusal};
use crate::domain::execution::ExecutionId;
use crate::domain::iam::{AegisRole, IdentityKind, ZaruTier};
use crate::domain::seal_session::{
    SealSession, SessionStatus, COLONY_SUSPENDED_MESSAGE, NOT_A_TEAM_MEMBER_MESSAGE,
};
use async_trait::async_trait;
use serde_json::json;
use std::sync::Mutex as StdMutex;

const TEAM: &str = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
/// A read the harness's context admits.
const READ: &str = "aegis.agent.list";

fn team() -> TenantId {
    TenantId::new(TEAM).unwrap()
}

/// `USER` as a consumer's verified identity records them.
fn consumer() -> Option<IdentityKind> {
    Some(IdentityKind::ConsumerUser {
        zaru_tier: ZaruTier::Pro,
        tenant_id: TenantId::for_consumer_user(USER).unwrap(),
    })
}

/// The team access a node reads: what it answers now, and each question it
/// was asked.
#[derive(Default)]
struct Standing {
    answer: StdMutex<Option<TeamSessionRefusal>>,
    asked: StdMutex<Vec<(String, TenantId)>>,
    /// Each team whose status alone it was asked.
    status_asked: StdMutex<Vec<TenantId>>,
}

impl Standing {
    fn answers(&self, answer: Option<TeamSessionRefusal>) {
        *self.answer.lock().unwrap() = answer;
    }

    fn asked(&self) -> Vec<(String, TenantId)> {
        self.asked.lock().unwrap().clone()
    }

    fn status_asked(&self) -> Vec<TenantId> {
        self.status_asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl TeamSessionAccess for Standing {
    async fn session_refusal(
        &self,
        user_sub: &str,
        tenant_id: &TenantId,
    ) -> Option<TeamSessionRefusal> {
        self.asked
            .lock()
            .unwrap()
            .push((user_sub.to_string(), tenant_id.clone()));
        *self.answer.lock().unwrap()
    }

    async fn status_refusal(&self, tenant_id: &TenantId) -> Option<TeamSessionRefusal> {
        self.status_asked.lock().unwrap().push(tenant_id.clone());
        *self.answer.lock().unwrap()
    }
}

/// The harness reading team access from a [`Standing`] that answers
/// `answer`.
async fn reading(answer: Option<TeamSessionRefusal>) -> (Harness, Arc<Standing>) {
    let h = harness().await;
    let standing = Arc::new(Standing::default());
    standing.answers(answer);
    h.service.set_team_session_access(standing.clone());
    (h, standing)
}

impl Harness {
    /// A session of `USER` in `tenant`, the attesting caller's identity
    /// kind recorded as `kind`, as `/v1/seal/attest` saves one.
    async fn session_of(&self, tenant: &TenantId, kind: Option<IdentityKind>) -> String {
        let token = format!("token-{}", uuid::Uuid::new_v4());
        let session = SealSession::new(
            self.agent_id,
            ExecutionId::new(),
            vec![],
            token.clone(),
            security_context("aegis.*"),
            tenant.clone(),
        )
        .with_principal_metadata(Some(USER.to_string()), Some(USER.to_string()), None, None)
        .with_caller_identity_kind(kind);
        self.sessions.save(session).await.unwrap();
        token
    }
}

/// One call of [`READ`] through the invoke route.
async fn call(h: &Harness, token: &str) -> Result<Value, SealSessionError> {
    h.route_tool(token, READ, json!({}), None).await
}

fn code(answer: &Result<Value, SealSessionError>) -> Option<&'static str> {
    answer.as_ref().err().map(|e| e.refusal().code)
}

/// True when `answer` is one of the two answers of the team read.
fn refused_by_the_team(answer: &Result<Value, SealSessionError>) -> bool {
    matches!(code(answer), Some("COLONY_SUSPENDED" | "NOT_A_TEAM_MEMBER"))
}

/// What the log is shown for a call the team read refused: the session as
/// revoked, as a workload's withdrawn binding is shown.
fn shown_as_revoked(e: &SealSessionError) -> bool {
    matches!(
        e,
        SealSessionError::Answered { shown, .. }
            if matches!(
                **shown,
                SealSessionError::SessionInactive(SessionStatus::Revoked { .. })
            )
    )
}

/// A call in a team that is now a suspended colony is refused 402
/// `COLONY_SUSPENDED` with its fixed sentence, before the tool runs.
#[tokio::test]
async fn a_call_in_a_suspended_colony_is_refused_402() {
    let (h, standing) = reading(Some(TeamSessionRefusal::Suspended)).await;
    let token = h.session_of(&team(), consumer()).await;

    let answer = call(&h, &token).await;
    let Err(e) = &answer else {
        panic!("a call in a suspended colony ran: {answer:?}");
    };
    let refusal = e.refusal();
    assert_eq!(
        (refusal.http_status, refusal.code),
        (402, "COLONY_SUSPENDED"),
        "{refusal:?}"
    );
    assert_eq!(refusal.message, COLONY_SUSPENDED_MESSAGE);
    assert!(shown_as_revoked(e), "{e:?}");
    assert_eq!(standing.asked(), vec![(USER.to_string(), team())]);
}

/// A call of a person who is no longer an active member of the team is
/// refused 403 `NOT_A_TEAM_MEMBER` with its fixed sentence.
#[tokio::test]
async fn a_call_of_a_person_no_longer_a_member_is_refused_403() {
    let (h, standing) = reading(Some(TeamSessionRefusal::NotAMember)).await;
    let token = h.session_of(&team(), consumer()).await;

    let answer = call(&h, &token).await;
    let Err(e) = &answer else {
        panic!("a call of a person who is not a member ran: {answer:?}");
    };
    let refusal = e.refusal();
    assert_eq!(
        (refusal.http_status, refusal.code),
        (403, "NOT_A_TEAM_MEMBER"),
        "{refusal:?}"
    );
    assert_eq!(refusal.message, NOT_A_TEAM_MEMBER_MESSAGE);
    assert!(shown_as_revoked(e), "{e:?}");
    assert_eq!(standing.asked(), vec![(USER.to_string(), team())]);
}

/// The team is read at each call, and the session's record is unchanged by
/// a refusal: a call is let through while the person is a member, refused
/// once they are not or the colony is suspended, and let through again
/// once neither holds.
#[tokio::test]
async fn the_team_is_read_at_each_call() {
    let (h, standing) = reading(None).await;
    let token = h.session_of(&team(), consumer()).await;

    let first = call(&h, &token).await;
    assert!(!refused_by_the_team(&first), "{first:?}");

    standing.answers(Some(TeamSessionRefusal::NotAMember));
    let second = call(&h, &token).await;
    assert_eq!(code(&second), Some("NOT_A_TEAM_MEMBER"), "{second:?}");

    standing.answers(Some(TeamSessionRefusal::Suspended));
    let third = call(&h, &token).await;
    assert_eq!(code(&third), Some("COLONY_SUSPENDED"), "{third:?}");

    standing.answers(None);
    let fourth = call(&h, &token).await;
    assert!(!refused_by_the_team(&fourth), "{fourth:?}");

    assert_eq!(standing.asked().len(), 4, "{:?}", standing.asked());
}

/// A user of another realm who switched into the team is read as a
/// consumer is.
#[tokio::test]
async fn another_realms_user_in_a_team_is_read() {
    let (h, standing) = reading(Some(TeamSessionRefusal::NotAMember)).await;
    let token = h
        .session_of(
            &team(),
            Some(IdentityKind::TenantUser {
                tenant_slug: "acme".to_string(),
            }),
        )
        .await;
    let answer = call(&h, &token).await;
    assert_eq!(code(&answer), Some("NOT_A_TEAM_MEMBER"), "{answer:?}");
    assert_eq!(standing.asked(), vec![(USER.to_string(), team())]);
}

/// A person's session in their own workspace asks no team.
#[tokio::test]
async fn a_session_in_a_persons_own_workspace_asks_no_team() {
    let (h, standing) = reading(Some(TeamSessionRefusal::NotAMember)).await;
    let token = h.session_of(&h.tenant, consumer()).await;
    let answer = call(&h, &token).await;
    assert!(!refused_by_the_team(&answer), "{answer:?}");
    assert!(standing.asked().is_empty(), "{:?}", standing.asked());
}

/// A team that cannot be read refuses the call as an internal failure and
/// tells the caller only its class.
#[tokio::test]
async fn a_team_that_cannot_be_read_refuses_the_call() {
    let (h, _) = reading(Some(TeamSessionRefusal::Unavailable)).await;
    let token = h.session_of(&team(), consumer()).await;
    let answer = call(&h, &token).await;
    assert!(
        matches!(
            &answer,
            Err(SealSessionError::InternalError(m)) if m.contains("team could not be read")
        ),
        "{answer:?}"
    );
    let refusal = answer.unwrap_err().refusal();
    assert_eq!(
        (refusal.http_status, refusal.code, refusal.internal),
        (500, "INTERNAL_ERROR", true),
        "{refusal:?}"
    );
}

/// A node given no team access refuses a switched-team session's call, as
/// a workload's session is refused on a node with no registry.
#[tokio::test]
async fn a_node_with_no_team_access_refuses_a_switched_team_sessions_call() {
    let h = harness().await;
    let token = h.session_of(&team(), consumer()).await;
    let answer = call(&h, &token).await;
    assert!(
        matches!(
            &answer,
            Err(SealSessionError::InternalError(m)) if m.contains("team access is not configured")
        ),
        "{answer:?}"
    );
}

/// The sessions that act in a team with no person's switch into it, as the
/// attesting caller's identity kind records them: a user of the team's own
/// realm, and a service account.
fn with_no_switch() -> [(&'static str, Option<IdentityKind>); 2] {
    [
        (
            "a user of the team's own realm",
            Some(IdentityKind::TenantUser {
                tenant_slug: TEAM.to_string(),
            }),
        ),
        (
            "a service account",
            Some(IdentityKind::ServiceAccount {
                client_id: "aegis-temporal-worker".to_string(),
            }),
        ),
    ]
}

/// A call in a suspended colony of a session no switch brought into the
/// team is refused 402 `COLONY_SUSPENDED` with its fixed sentence: the
/// colony's status is read, and no membership.
#[tokio::test]
async fn a_call_with_no_switch_in_a_suspended_colony_is_refused_402() {
    for (who, kind) in with_no_switch() {
        let (h, standing) = reading(Some(TeamSessionRefusal::Suspended)).await;
        let token = h.session_of(&team(), kind).await;

        let answer = call(&h, &token).await;
        let Err(e) = &answer else {
            panic!("{who}: a call in a suspended colony ran: {answer:?}");
        };
        let refusal = e.refusal();
        assert_eq!(
            (refusal.http_status, refusal.code),
            (402, "COLONY_SUSPENDED"),
            "{who}: {refusal:?}"
        );
        assert_eq!(refusal.message, COLONY_SUSPENDED_MESSAGE, "{who}");
        assert!(shown_as_revoked(e), "{who}: {e:?}");
        assert_eq!(standing.status_asked(), vec![team()], "{who}");
        assert!(standing.asked().is_empty(), "{who}: {:?}", standing.asked());
    }
}

/// In an active team such a session's calls go on, the colony's status read
/// at each one: refused once the colony is suspended, and let through again
/// once it is not.
#[tokio::test]
async fn a_call_with_no_switch_in_an_active_team_goes_on_and_is_read_each_time() {
    for (who, kind) in with_no_switch() {
        let (h, standing) = reading(None).await;
        let token = h.session_of(&team(), kind).await;

        let first = call(&h, &token).await;
        assert!(!refused_by_the_team(&first), "{who}: {first:?}");
        assert!(
            !matches!(&first, Err(SealSessionError::InternalError(m)) if m.contains("team")),
            "{who}: {first:?}"
        );

        standing.answers(Some(TeamSessionRefusal::Suspended));
        let second = call(&h, &token).await;
        assert_eq!(code(&second), Some("COLONY_SUSPENDED"), "{who}: {second:?}");

        standing.answers(None);
        let third = call(&h, &token).await;
        assert!(!refused_by_the_team(&third), "{who}: {third:?}");

        assert_eq!(standing.status_asked().len(), 3, "{who}");
        assert!(standing.asked().is_empty(), "{who}: {:?}", standing.asked());
    }
}

/// An operator's session in a team is not read: operators are who puts a
/// suspended team right.
#[tokio::test]
async fn an_operators_session_in_a_team_is_not_read() {
    let (h, standing) = reading(Some(TeamSessionRefusal::Suspended)).await;
    let token = h
        .session_of(
            &team(),
            Some(IdentityKind::Operator {
                aegis_role: AegisRole::Admin,
            }),
        )
        .await;
    let answer = call(&h, &token).await;
    assert!(!refused_by_the_team(&answer), "{answer:?}");
    assert!(
        standing.status_asked().is_empty(),
        "{:?}",
        standing.status_asked()
    );
    assert!(standing.asked().is_empty(), "{:?}", standing.asked());
}

/// A colony whose status cannot be read refuses such a session's call as an
/// internal failure.
#[tokio::test]
async fn a_status_that_cannot_be_read_refuses_a_call_with_no_switch() {
    for (who, kind) in with_no_switch() {
        let (h, _) = reading(Some(TeamSessionRefusal::Unavailable)).await;
        let token = h.session_of(&team(), kind).await;
        let answer = call(&h, &token).await;
        assert!(
            matches!(
                &answer,
                Err(SealSessionError::InternalError(m)) if m.contains("team could not be read")
            ),
            "{who}: {answer:?}"
        );
    }
}

/// A node given no team access refuses such a session's call.
#[tokio::test]
async fn a_node_with_no_team_access_refuses_a_call_with_no_switch() {
    for (who, kind) in with_no_switch() {
        let h = harness().await;
        let token = h.session_of(&team(), kind).await;
        let answer = call(&h, &token).await;
        assert!(
            matches!(
                &answer,
                Err(SealSessionError::InternalError(m))
                    if m.contains("team access is not configured")
            ),
            "{who}: {answer:?}"
        );
    }
}
