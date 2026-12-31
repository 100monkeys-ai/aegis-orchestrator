// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Telling a person that requests wait for their answer
//!
//! A gated tool call or a workflow's human gate waits until its person
//! answers; a workload's call waits for the people who may answer it. Each
//! minute one node asks the store whom something has waited
//! [`WAIT_MINUTES`] for, and tells the [`ApprovalNotifier`] of each of them:
//! who, how many, and when the newest were asked for, never what about.
//!
//! It tells of a person for as long as something waits. How often the person
//! hears of it is the notifier's to keep, because it keeps it for every node.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::domain::repository::RepositoryError;

/// How long a request waits before its person is told.
pub const WAIT_MINUTES: i64 = 10;

/// How often the store is asked.
pub const INTERVAL: Duration = Duration::from_secs(60);

/// How many people the notifier is told of at once.
const AT_ONCE: usize = 4;

/// A person whose answer something has waited long enough for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonWaitedOn {
    pub user_sub: String,
    /// Everything that waits for them now, the newest included.
    pub waiting: i64,
    /// When the newest of these was asked for.
    pub newest_at: DateTime<Utc>,
    /// When the newest that has waited long enough was asked for.
    pub newest_due_at: DateTime<Utc>,
}

#[async_trait]
pub trait WaitingApprovals: Send + Sync {
    /// Everyone for whom something waits that was asked for at `asked_by` or
    /// before. A workload's call is nobody's own: it counts for each person
    /// who may answer it, a personal workspace's person or a team's managers.
    /// So does every other request those people answer: a team's `host-admin`
    /// step, the review of a run entering a deploy environment, and a
    /// person's change to a team's secret, which its own person answers too.
    async fn waited_on(
        &self,
        asked_by: DateTime<Utc>,
    ) -> Result<Vec<PersonWaitedOn>, RepositoryError>;
}

#[async_trait]
pub trait ApprovalNotifier: Send + Sync {
    async fn tell(&self, person: &PersonWaitedOn) -> Result<(), String>;
}

/// What one run did, in people.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NoticesDone {
    pub told: usize,
    pub failed: usize,
}

pub struct ApprovalNotices {
    waiting: Arc<dyn WaitingApprovals>,
    notifier: Arc<dyn ApprovalNotifier>,
}

impl ApprovalNotices {
    pub fn new(waiting: Arc<dyn WaitingApprovals>, notifier: Arc<dyn ApprovalNotifier>) -> Self {
        Self { waiting, notifier }
    }

    /// Tell of everyone waited on at `now`. One who cannot be told of stops
    /// nobody else; the next run tells of them again.
    pub async fn run(&self, now: DateTime<Utc>) -> Result<NoticesDone, RepositoryError> {
        let people = self
            .waiting
            .waited_on(now - chrono::Duration::minutes(WAIT_MINUTES))
            .await?;
        let mut done = NoticesDone::default();
        for few in people.chunks(AT_ONCE) {
            let answers =
                futures::future::join_all(few.iter().map(|person| self.notifier.tell(person)))
                    .await;
            for (person, answer) in few.iter().zip(answers) {
                match answer {
                    Ok(()) => done.told += 1,
                    Err(e) => {
                        done.failed += 1;
                        tracing::debug!(user_sub = %person.user_sub, error = %e, "A person was not told that requests wait for them");
                    }
                }
            }
        }
        Ok(done)
    }

    /// One tick of the duty: a run, and what it did in the log.
    pub async fn tick(&self) {
        match self.run(Utc::now()).await {
            Ok(done) if done.failed > 0 => tracing::warn!(
                told = done.told,
                failed = done.failed,
                "Some people were not told that requests wait for them; the next run tries again"
            ),
            Ok(done) => tracing::debug!(told = done.told, "Told of requests that wait"),
            Err(e) => tracing::error!(
                error = %e,
                "Whom requests wait for could not be read; the next run tries again"
            ),
        }
    }
}

#[cfg(test)]
#[path = "approval_notices_tests.rs"]
mod tests;
