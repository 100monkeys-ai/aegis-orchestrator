// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The offer by which a team's Owner hands it to another member (ADR-111,
//! Update `ownership-transfer-2026-12-31`).
//!
//! An offer changes nothing of the team. Only its acceptance does, and that
//! is one transaction ([`OwnershipOfferRepository::accept`]).

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::team::TeamId;

/// The days an offer waits for an answer: the life of an invitation.
pub const OFFER_DAYS: i64 = 7;

/// Whether an offer waits, and how one that does not has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfferStatus {
    Pending,
    Accepted,
    /// The Owner took it back.
    Withdrawn,
    /// The Owner made another offer.
    Replaced,
    /// The receiver said no.
    Declined,
    /// Nobody answered in time.
    Lapsed,
    /// The receiver is no longer an active member.
    MemberLeft,
}

impl OfferStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Withdrawn => "withdrawn",
            Self::Replaced => "replaced",
            Self::Declined => "declined",
            Self::Lapsed => "lapsed",
            Self::MemberLeft => "member_left",
        }
    }
}

impl std::str::FromStr for OfferStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "accepted" => Ok(Self::Accepted),
            "withdrawn" => Ok(Self::Withdrawn),
            "replaced" => Ok(Self::Replaced),
            "declined" => Ok(Self::Declined),
            "lapsed" => Ok(Self::Lapsed),
            "member_left" => Ok(Self::MemberLeft),
            other => Err(format!("unknown ownership offer status: {other}")),
        }
    }
}

/// One offer of a team to one of its members.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnershipOffer {
    pub id: Uuid,
    pub team_id: TeamId,
    /// The Owner who offers.
    pub from_user_id: String,
    /// The member who may accept.
    pub to_user_id: String,
    pub status: OfferStatus,
    pub offered_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
}

impl OwnershipOffer {
    pub fn new(team_id: TeamId, from_user_id: &str, to_user_id: &str, now: DateTime<Utc>) -> Self {
        Self {
            id: Uuid::new_v4(),
            team_id,
            from_user_id: from_user_id.to_string(),
            to_user_id: to_user_id.to_string(),
            status: OfferStatus::Pending,
            offered_at: now,
            expires_at: now + Duration::days(OFFER_DAYS),
            closed_at: None,
        }
    }

    /// Whether `user_id` may answer it at `now`.
    pub fn waits_for(&self, user_id: &str, now: DateTime<Utc>) -> bool {
        self.status == OfferStatus::Pending && self.to_user_id == user_id && now < self.expires_at
    }
}

/// The offers, as stored.
#[async_trait]
pub trait OwnershipOfferRepository: Send + Sync {
    /// Store `offer` in place of the one that waits, and answer that one.
    /// `None`, with nothing stored, when the team is no longer active and its
    /// offerer's, or the receiver no longer an active member.
    async fn offer(
        &self,
        offer: &OwnershipOffer,
    ) -> Result<Option<Vec<OwnershipOffer>>, RepositoryError>;

    /// The team's last offer, whether it waits or has ended.
    async fn latest(&self, team_id: &TeamId) -> Result<Option<OwnershipOffer>, RepositoryError>;

    /// End an offer that waits with `outcome`; `false` when it no longer
    /// does.
    async fn close(&self, id: Uuid, outcome: OfferStatus) -> Result<bool, RepositoryError>;

    /// Hand the team over: the receiver becomes its Owner, the offerer an
    /// Admin, the offer is accepted and both bills are owed. All of it or
    /// nothing; `false`, with nothing stored, when the offer no longer waits
    /// or the team or the receiver is not as it was offered.
    async fn accept(&self, offer: &OwnershipOffer) -> Result<bool, RepositoryError>;

    /// End every offer that waited past its time at `now`, and answer them.
    async fn lapse(&self, now: DateTime<Utc>) -> Result<Vec<OwnershipOffer>, RepositoryError>;
}
