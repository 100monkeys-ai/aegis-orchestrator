// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A person's own account: whether it is closing, closing it, and keeping it.
//!
//! | Method | Path | Answers |
//! |---|---|---|
//! | `GET` | `/v1/account/closing` | 200 `{state, closed_at, restore_until, teams}` |
//! | `POST` | `/v1/account/closing` | the same, closed; 409 `owns_teams` while the person owns a team |
//! | `DELETE` | `/v1/account/closing` | the same, open again; 409 `too_late` once its time is over |
//!
//! Only a consumer's own sign-in reaches them, and always for their own
//! tenant. While `spec.tenant_erasure.enabled` is false each answers 404
//! `not_available`: an account that would never be erased is not closed.

use std::sync::Arc;

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};

use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity};
use aegis_orchestrator_core::domain::team::{MembershipRepository, TeamRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::account_closing::{AccountState, AccountTenants};
use aegis_orchestrator_core::infrastructure::tenant_erasure::GRACE_DAYS;

use super::admin_tenant_work::{end_all, TenantWork};

#[derive(Clone)]
pub(crate) struct AccountClosingState {
    pub(crate) enabled: bool,
    pub(crate) tenants: Option<Arc<dyn AccountTenants>>,
    pub(crate) teams: Option<Arc<dyn TeamRepository>>,
    pub(crate) memberships: Option<Arc<dyn MembershipRepository>>,
    /// What closing ends beside the tenant's own row.
    pub(crate) work: Arc<dyn TenantWork>,
}

pub(crate) fn account_closing_router(state: AccountClosingState) -> Router {
    Router::new()
        .route(
            "/v1/account/closing",
            get(read_account).post(close_account).delete(keep_account),
        )
        .with_state(state)
}

fn refusal(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

fn failed(error: impl std::fmt::Display) -> Response {
    tracing::error!(error = %format!("{error:#}"), "an account's closing failed");
    refusal(StatusCode::INTERNAL_SERVER_ERROR, "account_closing_failed")
}

struct Account<'a> {
    sub: String,
    tenant: TenantId,
    tenants: &'a Arc<dyn AccountTenants>,
    teams: &'a Arc<dyn TeamRepository>,
    memberships: &'a Arc<dyn MembershipRepository>,
}

impl AccountClosingState {
    #[allow(clippy::result_large_err)]
    fn account(&self, identity: Option<Extension<UserIdentity>>) -> Result<Account<'_>, Response> {
        let Some(Extension(identity)) = identity else {
            return Err(refusal(StatusCode::UNAUTHORIZED, "unauthenticated"));
        };
        if !matches!(identity.identity_kind, IdentityKind::ConsumerUser { .. }) {
            return Err(refusal(StatusCode::FORBIDDEN, "consumer_account_required"));
        }
        if !self.enabled {
            return Err(refusal(StatusCode::NOT_FOUND, "not_available"));
        }
        let (Some(tenants), Some(teams), Some(memberships)) =
            (&self.tenants, &self.teams, &self.memberships)
        else {
            return Err(refusal(StatusCode::SERVICE_UNAVAILABLE, "no_database"));
        };
        // From the subject, never from the request's workspace.
        let tenant = TenantId::for_consumer_user(&identity.sub).map_err(failed)?;
        Ok(Account {
            sub: identity.sub,
            tenant,
            tenants,
            teams,
            memberships,
        })
    }
}

impl Account<'_> {
    /// The teams the person owns, each with how many others are in it.
    #[allow(clippy::result_large_err)]
    async fn owned_teams(&self) -> Result<Vec<Value>, Response> {
        let mut owned = Vec::new();
        for team in self.teams.find_by_owner(&self.sub).await.map_err(failed)? {
            let members = self
                .memberships
                .count_active(&team.id)
                .await
                .map_err(failed)?;
            owned.push(json!({
                "id": team.id.to_string(),
                "display_name": team.display_name,
                "other_members": members.saturating_sub(1),
            }));
        }
        Ok(owned)
    }

    #[allow(clippy::result_large_err)]
    async fn state(&self) -> Result<AccountState, Response> {
        match self.tenants.state(&self.tenant).await {
            Ok(Some(state)) => Ok(state),
            Ok(None) => Err(refusal(StatusCode::CONFLICT, "not_provisioned")),
            Err(e) => Err(failed(e)),
        }
    }

    fn answer(state: AccountState, teams: Vec<Value>) -> Response {
        let body = match state {
            AccountState::Closed(at) => json!({
                "state": "closing",
                "closed_at": at,
                "restore_until": restore_until(at),
                "teams": teams,
            }),
            AccountState::Open | AccountState::Suspended => json!({
                "state": "open",
                "closed_at": null,
                "restore_until": null,
                "teams": teams,
            }),
        };
        Json(body).into_response()
    }
}

fn restore_until(closed_at: DateTime<Utc>) -> DateTime<Utc> {
    closed_at + Duration::days(GRACE_DAYS)
}

/// Tell every node that `tenant` is closed, and end its runs, to the end also
/// when the person's request goes away. A run that is left keeps nobody's
/// account open: closing it once more ends it.
async fn end_work(work: Arc<dyn TenantWork>, tenant: TenantId) {
    let ending = tokio::spawn(async move {
        work.deleted(&tenant);
        match end_all(work.as_ref(), &tenant).await {
            Ok(runs) => tracing::info!(tenant = %tenant, ended = runs.ended, left = runs.left,
                "the runs of a closed account were ended"),
            Err(e) => tracing::error!(tenant = %tenant, error = %format!("{e:#}"),
                "the runs of a closed account could not be read"),
        }
    });
    if let Err(e) = ending.await {
        tracing::error!(error = %e, "ending a closed account's runs did not finish");
    }
}

#[allow(clippy::result_large_err)]
async fn read_account(
    State(state): State<AccountClosingState>,
    identity: Option<Extension<UserIdentity>>,
) -> Result<Response, Response> {
    let account = state.account(identity)?;
    let current = account.state().await?;
    Ok(Account::answer(current, account.owned_teams().await?))
}

#[allow(clippy::result_large_err)]
async fn close_account(
    State(state): State<AccountClosingState>,
    identity: Option<Extension<UserIdentity>>,
) -> Result<Response, Response> {
    let account = state.account(identity)?;
    match account.state().await? {
        // Asked twice: the first time counts.
        closed @ AccountState::Closed(_) => {
            end_work(state.work.clone(), account.tenant.clone()).await;
            return Ok(Account::answer(closed, Vec::new()));
        }
        // Keeping the account later would lift the suspension.
        AccountState::Suspended => return Err(refusal(StatusCode::CONFLICT, "suspended")),
        AccountState::Open => {}
    }
    let teams = account.owned_teams().await?;
    if !teams.is_empty() {
        return Err((
            StatusCode::CONFLICT,
            Json(json!({ "error": "owns_teams", "teams": teams })),
        )
            .into_response());
    }
    account
        .tenants
        .close(&account.tenant, &account.sub)
        .await
        .map_err(failed)?;
    tracing::info!(tenant = %account.tenant.as_str(), "a person closed their account");
    end_work(state.work.clone(), account.tenant.clone()).await;
    Ok(Account::answer(account.state().await?, Vec::new()))
}

#[allow(clippy::result_large_err)]
async fn keep_account(
    State(state): State<AccountClosingState>,
    identity: Option<Extension<UserIdentity>>,
) -> Result<Response, Response> {
    let account = state.account(identity)?;
    if let AccountState::Closed(_) = account.state().await? {
        let opened = account
            .tenants
            .reopen(&account.tenant, Utc::now() - Duration::days(GRACE_DAYS))
            .await
            .map_err(failed)?;
        if !opened {
            return Err(refusal(StatusCode::CONFLICT, "too_late"));
        }
        tracing::info!(tenant = %account.tenant.as_str(), "a person kept their account");
    }
    Ok(Account::answer(
        account.state().await?,
        account.owned_teams().await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::handlers::admin_tenant_work::UnfinishedRun;
    use crate::daemon::handlers::test_support::{
        consumer, identity_provider, send, serve, service_account, Memberships, Teams,
    };
    use aegis_orchestrator_core::domain::team::Team;
    use aegis_orchestrator_core::domain::tenancy::TenantTier;
    use async_trait::async_trait;
    use reqwest::Method;
    use std::collections::HashMap;
    use std::sync::Mutex;

    const ANN: &str = "0b1e2c3d-0000-4000-8000-000000000001";
    const PATH: &str = "/v1/account/closing";

    #[derive(Default)]
    struct FakeTenants(Mutex<HashMap<String, AccountState>>);

    #[async_trait]
    impl AccountTenants for FakeTenants {
        async fn state(&self, tenant: &TenantId) -> anyhow::Result<Option<AccountState>> {
            Ok(self.0.lock().unwrap().get(tenant.as_str()).copied())
        }
        async fn close(&self, tenant: &TenantId, _: &str) -> anyhow::Result<()> {
            let closed = AccountState::Closed(Utc::now());
            self.0
                .lock()
                .unwrap()
                .insert(tenant.as_str().to_string(), closed);
            Ok(())
        }
        async fn reopen(
            &self,
            tenant: &TenantId,
            closed_after: DateTime<Utc>,
        ) -> anyhow::Result<bool> {
            let mut held = self.0.lock().unwrap();
            let state = held.get_mut(tenant.as_str()).unwrap();
            let within = matches!(state, AccountState::Closed(at) if *at > closed_after);
            if within {
                *state = AccountState::Open;
            }
            Ok(within)
        }
    }

    /// The person's unfinished runs, and what was done beside the tenant's
    /// own row, in order.
    #[derive(Default)]
    struct Work {
        runs: Mutex<Vec<UnfinishedRun>>,
        done: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl TenantWork for Work {
        fn closed(&self, _: &TenantId, _: &str) {
            unreachable!("a person's account is not suspended by closing it")
        }
        fn deleted(&self, tenant: &TenantId) {
            self.done.lock().unwrap().push(format!("told of {tenant}"));
        }
        async fn unfinished(&self, _: &TenantId) -> anyhow::Result<Vec<UnfinishedRun>> {
            Ok(self.runs.lock().unwrap().clone())
        }
        async fn end(&self, _: &TenantId, run: UnfinishedRun) -> anyhow::Result<()> {
            self.done.lock().unwrap().push(format!("{run:?}"));
            self.runs.lock().unwrap().retain(|held| *held != run);
            Ok(())
        }
    }

    async fn base(enabled: bool, state: AccountState, teams: Vec<Team>) -> String {
        base_over(enabled, state, teams, Arc::default()).await
    }

    async fn base_over(
        enabled: bool,
        state: AccountState,
        teams: Vec<Team>,
        work: Arc<Work>,
    ) -> String {
        let tenant = TenantId::for_consumer_user(ANN).unwrap();
        let held = HashMap::from([(tenant.as_str().to_string(), state)]);
        serve(
            account_closing_router(AccountClosingState {
                enabled,
                tenants: Some(Arc::new(FakeTenants(Mutex::new(held)))),
                teams: Some(Arc::new(Teams(teams))),
                memberships: Some(Arc::new(Memberships(Vec::new()))),
                work,
            }),
            Some(identity_provider(&[
                ("ann", consumer(ANN), ""),
                ("machine", service_account(), ""),
            ])),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn an_account_is_closed_and_kept_again() {
        let base = base(true, AccountState::Open, Vec::new()).await;
        let (status, body) = send(&base, &Method::POST, PATH, &None, Some("ann")).await;
        assert_eq!((status, &body["state"]), (200, &json!("closing")));
        assert!(body["restore_until"].is_string());
        let (status, body) = send(&base, &Method::DELETE, PATH, &None, Some("ann")).await;
        assert_eq!((status, &body["state"]), (200, &json!("open")));
    }

    /// Every node is told before the runs are ended, so that none starts
    /// another one. Asked for again, what was left is ended.
    #[tokio::test]
    async fn closing_an_account_ends_what_it_has_running() {
        use aegis_orchestrator_core::domain::execution::ExecutionId;
        let run = UnfinishedRun::Agent(ExecutionId::new());
        let work = Arc::new(Work::default());
        work.runs.lock().unwrap().push(run);
        let base = base_over(true, AccountState::Open, Vec::new(), work.clone()).await;
        let (status, _) = send(&base, &Method::POST, PATH, &None, Some("ann")).await;
        assert_eq!(status, 200);
        let own = TenantId::for_consumer_user(ANN).unwrap();
        let expected = [format!("told of {own}"), format!("{run:?}")];
        assert_eq!(*work.done.lock().unwrap(), expected);

        work.runs.lock().unwrap().push(run);
        let (status, _) = send(&base, &Method::POST, PATH, &None, Some("ann")).await;
        assert_eq!(status, 200);
        assert!(work.runs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_owner_of_a_team_is_told_which_and_nothing_is_closed() {
        let team = Team::provision("Duo".into(), ANN.into(), TenantTier::Business).unwrap();
        let base = base(true, AccountState::Open, vec![team]).await;
        let (status, body) = send(&base, &Method::POST, PATH, &None, Some("ann")).await;
        assert_eq!((status, &body["error"]), (409, &json!("owns_teams")));
        assert_eq!(body["teams"][0]["display_name"], "Duo");
        let (_, body) = send(&base, &Method::GET, PATH, &None, Some("ann")).await;
        assert_eq!(body["state"], "open");
    }

    #[tokio::test]
    async fn an_account_past_its_time_is_not_kept() {
        let long_ago = Utc::now() - Duration::days(GRACE_DAYS + 1);
        let base = base(true, AccountState::Closed(long_ago), Vec::new()).await;
        let (status, body) = send(&base, &Method::DELETE, PATH, &None, Some("ann")).await;
        assert_eq!((status, &body["error"]), (409, &json!("too_late")));
    }

    #[tokio::test]
    async fn while_erasing_is_off_no_account_is_closed() {
        let base = base(false, AccountState::Open, Vec::new()).await;
        for method in [Method::GET, Method::POST, Method::DELETE] {
            let (status, body) = send(&base, &method, PATH, &None, Some("ann")).await;
            assert_eq!((status, &body["error"]), (404, &json!("not_available")));
        }
    }

    #[tokio::test]
    async fn only_a_consumers_own_sign_in_is_served() {
        let base = base(true, AccountState::Open, Vec::new()).await;
        let (status, _) = send(&base, &Method::POST, PATH, &None, Some("machine")).await;
        assert_eq!(status, 403);
        let (status, _) = send(&base, &Method::POST, PATH, &None, None).await;
        assert_eq!(status, 401);
    }
}
