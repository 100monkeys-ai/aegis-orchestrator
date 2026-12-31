// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Tells the web client who has requests that wait for their answer. The web
//! client mails the person, at most once an hour however often and by however
//! many nodes it is told, and not when they switched these mails off.

use std::sync::Arc;

use aegis_orchestrator_core::application::approval_notices::{
    ApprovalNotices, ApprovalNotifier, PersonWaitedOn,
};
use aegis_orchestrator_core::infrastructure::repositories::postgres_approval_notices::PostgresWaitingApprovals;
use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::json;

use crate::daemon::handlers::payment_notice;
use crate::daemon::state::AppState;

struct WebClient {
    url: String,
    secret: String,
}

fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[async_trait]
impl ApprovalNotifier for WebClient {
    async fn tell(&self, person: &PersonWaitedOn) -> Result<(), String> {
        let notice = json!({
            "user_id": person.user_sub,
            "waiting": person.waiting,
            "newest_at": rfc3339(person.newest_at),
            "newest_due_at": rfc3339(person.newest_due_at),
        });
        let status = payment_notice::post(&self.url, &self.secret, "approvals-notice", &notice)
            .await
            .map_err(|e| e.to_string())?;
        match status.is_success() {
            true => Ok(()),
            false => Err(format!("the web client answered {status}")),
        }
    }
}

/// What the duty runs; `None` on a node with no database or no web client,
/// which has nothing to read or nobody to tell.
pub(crate) fn notices(state: &AppState) -> Option<Arc<ApprovalNotices>> {
    let (Some(pool), Some(url), Some(secret)) = (
        state.db_pool.as_ref(),
        state.zaru_url.clone(),
        state.zaru_internal_secret.clone(),
    ) else {
        return None;
    };
    Some(Arc::new(ApprovalNotices::new(
        Arc::new(PostgresWaitingApprovals::new(pool.clone())),
        Arc::new(WebClient { url, secret }),
    )))
}

#[cfg(test)]
#[path = "approval_notices_tests.rs"]
mod tests;
