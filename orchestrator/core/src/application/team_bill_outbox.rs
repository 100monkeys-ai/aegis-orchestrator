// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a team owes at Stripe, billed after its members changed or the team
//! was deleted (ADR-111, DEC-111 clauses 1 and 4).
//!
//! The transaction that stores a join, a removal or a deletion also writes
//! that the team's bill is owed (`pending_team_bills`): one row for a team,
//! however many changes wait. [`TeamBillDrain`] runs on every node. It claims
//! due rows (a claim is exclusive and leased, as a vault delete's is), tells
//! Stripe how the team is when it does so, not how it was when the row was
//! written, and removes the row only once Stripe has answered. A failure
//! keeps the row and retries it after the backoff of
//! [`super::vault_delete_outbox`].
//!
//! Stripe's own event of a subscription owes the same bill when it shows a
//! seat line that is not what the team's members make it
//! ([`TeamBillQueue::owe`]): a quantity edited at Stripe is put back.
//!
//! A team that is gone is billed nothing more: its own subscription is
//! cancelled, and its owner's seats are lowered to what their other teams
//! use. A team that was handed over ends the same way for who owned it, and
//! its seats are then set on the new owner's subscription (clause 11).

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::application::billing_service::BillingService;
use crate::application::vault_delete_outbox::{backoff, CLAIM_LEASE};
use crate::domain::team::{MembershipRepository, Team, TeamId, TeamRepository};
use crate::domain::tenant::TenantId;

/// The most teams one drain bills. With [`BILL_TIMEOUT`] it ends well within
/// the lease of its claim, so no other node bills the same team meanwhile.
pub const CLAIM_LIMIT: i64 = 10;
/// How long one team's bill may take before it counts as not answered.
pub const BILL_TIMEOUT: Duration = Duration::from_secs(20);

/// A team whose billing Stripe has not confirmed yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTeamBill {
    /// Another one after each change, so that finishing the bill of an
    /// earlier one never removes what a later one owes.
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub owner_user_id: String,
    /// Who owned the team before it was handed over, and is still to be
    /// settled; empty when it was not.
    pub former_owners: Vec<String>,
    /// Attempts made before this one.
    pub attempts: i32,
}

/// The bills owed, as stored.
#[async_trait]
pub trait TeamBillQueue: Send + Sync {
    /// Claim up to `limit` due rows for `node` for `lease`: rows no other
    /// live claim holds. Two concurrent claims never return the same row.
    async fn claim(
        &self,
        node: &str,
        limit: i64,
        lease: Duration,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Vec<PendingTeamBill>>;
    /// Stripe confirmed: the row is removed, unless it owes a later change.
    async fn complete(&self, id: Uuid) -> anyhow::Result<()>;
    /// Not done: kept, released, and due again at `next`.
    async fn retry_later(&self, id: Uuid, error: &str, next: DateTime<Utc>) -> anyhow::Result<()>;
    /// Owe the bill of `team` apart from a change of its members: Stripe
    /// holds another number of seats than they make. As a change owes it:
    /// one row for a team, and none while it has no running Stripe
    /// subscription.
    async fn owe(&self, team: &TeamId) -> anyhow::Result<()>;
}

/// What one drain did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DrainReport {
    pub claimed: usize,
    pub completed: usize,
    pub retried: usize,
}

pub struct TeamBillDrain {
    queue: Arc<dyn TeamBillQueue>,
    teams: Arc<dyn TeamRepository>,
    memberships: Arc<dyn MembershipRepository>,
    billing: Arc<dyn BillingService>,
    node: String,
}

impl TeamBillDrain {
    pub fn new(
        queue: Arc<dyn TeamBillQueue>,
        teams: Arc<dyn TeamRepository>,
        memberships: Arc<dyn MembershipRepository>,
        billing: Arc<dyn BillingService>,
        node: impl Into<String>,
    ) -> Self {
        Self {
            queue,
            teams,
            memberships,
            billing,
            node: node.into(),
        }
    }

    /// Claim the due bills and send each.
    pub async fn drain_once(&self, now: DateTime<Utc>) -> anyhow::Result<DrainReport> {
        let claimed = self
            .queue
            .claim(&self.node, CLAIM_LIMIT, CLAIM_LEASE, now)
            .await?;
        let mut report = DrainReport {
            claimed: claimed.len(),
            ..Default::default()
        };
        for owed in claimed {
            let sent = tokio::time::timeout(BILL_TIMEOUT, self.settle(&owed))
                .await
                .context("no answer from Stripe in time")
                .and_then(|settled| settled);
            match sent {
                Ok(()) => {
                    self.queue.complete(owed.id).await?;
                    report.completed += 1;
                }
                Err(e) => {
                    let next = now
                        + chrono::Duration::from_std(backoff(owed.attempts))
                            .unwrap_or_else(|_| chrono::Duration::hours(6));
                    self.queue
                        .retry_later(owed.id, &e.to_string(), next)
                        .await?;
                    report.retried += 1;
                }
            }
        }
        Ok(report)
    }

    /// Tell Stripe how the team is now. It may run again for a bill that was
    /// sent and not yet removed, so sending twice is the same as sending once.
    async fn settle(&self, owed: &PendingTeamBill) -> anyhow::Result<()> {
        let Some(team) = self.teams.find_by_tenant_id(&owed.tenant_id).await? else {
            return self.end(owed).await;
        };
        if !owed.former_owners.is_empty() {
            return self.hand_over(owed, &team).await;
        }
        let members = self.memberships.count_active(&team.id).await?;
        self.billing
            .bill_seats(&team.tenant_id, members, owed.id)
            .await?;
        Ok(())
    }

    /// End every charge for a deleted team, for its owner and for whoever
    /// owned it before and was not settled yet.
    async fn end(&self, owed: &PendingTeamBill) -> anyhow::Result<()> {
        self.billing
            .cancel_team_subscription(&owed.tenant_id)
            .await?;
        for former in &owed.former_owners {
            if *former != owed.owner_user_id {
                self.lower_seats_of(former).await?;
            }
        }
        self.lower_seats_of(&owed.owner_user_id).await
    }

    /// A team that was handed over: what was paid for it ends as it does when
    /// a team is deleted, and its seats go on the new owner's subscription.
    async fn hand_over(&self, owed: &PendingTeamBill, team: &Team) -> anyhow::Result<()> {
        self.billing
            .cancel_team_subscription(&team.tenant_id)
            .await?;
        for former in &owed.former_owners {
            if *former != team.owner_user_id {
                self.lower_seats_of(former).await?;
            }
        }
        let mut teams = Vec::new();
        for theirs in self.teams.find_by_owner(&team.owner_user_id).await? {
            let members = self.memberships.count_active(&theirs.id).await?;
            teams.push((theirs.tenant_id, members));
        }
        let owner = TenantId::for_consumer_user(&team.owner_user_id)?;
        self.billing
            .bill_owner_seats(&owner, &teams, owed.id)
            .await?;
        Ok(())
    }

    /// Seats at Stripe do not say which team they were bought for, so a
    /// person keeps as many as their teams use now beyond the seats each
    /// includes.
    async fn lower_seats_of(&self, user_id: &str) -> anyhow::Result<()> {
        let mut needed = 0u32;
        for team in self.teams.find_by_owner(user_id).await? {
            let members = self.memberships.count_active(&team.id).await?;
            needed = needed.saturating_add(members.saturating_sub(team.tier.included_seats()));
        }
        let owner = TenantId::for_consumer_user(user_id)?;
        self.billing.lower_owner_seats(&owner, needed).await?;
        Ok(())
    }
}
