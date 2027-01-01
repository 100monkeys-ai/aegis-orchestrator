// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A team is handed to another member, who agrees and pays from then on
//! (ADR-111, Update `ownership-transfer-2026-12-31`; DEC-111 clause 11).
//!
//! The Owner offers; the receiver accepts, and needs an active Business or
//! Enterprise subscription of their own to do so. What is stored by an
//! acceptance is one transaction. Stripe is told after it, by
//! [`team_bill_outbox`](super::team_bill_outbox), so a fault there undoes
//! nothing.
//!
//! Whether teams are handed over at all is [`HANDED_OVER`].

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::application::billing_service::teams_their_owner_pays_for;
use crate::application::effective_tier_service::EffectiveTierService;
use crate::domain::billing::SubscriptionStatus;
use crate::domain::repository::RepositoryError;
use crate::domain::team::{
    MembershipRepository, Team, TeamEvent, TeamId, TeamRepository, TeamStatus,
};
use crate::domain::team_ownership::{OfferStatus, OwnershipOffer, OwnershipOfferRepository};
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::repositories::BillingRepository;

/// Whether teams are handed over. While this is `false` an offer and an
/// acceptance are refused and no offer is shown, so no owner changes and no
/// bill of a handover is ever owed. `true` switches all of it on; the web
/// client follows what the server answers.
pub const HANDED_OVER: bool = false;

/// Why a handover's step was refused.
#[derive(Debug, thiserror::Error)]
pub enum OwnershipError {
    #[error("handing a team to another member is not available yet; nothing was changed")]
    NotAvailable,
    #[error("only the team's owner can offer it or withdraw an offer")]
    NotOwner,
    #[error("no offer of this team waits for your answer")]
    NoOffer,
    #[error("a team can be offered only to another active member of it")]
    NotAMember,
    #[error("a suspended team cannot be handed over; its plan has to be paid again first")]
    Suspended,
    /// The receiver has no active Business or Enterprise subscription of
    /// their own; `payment_due` when they have one whose payment failed.
    #[error("{}", no_plan(.payment_due))]
    NoPlan { payment_due: bool },
    #[error("the team or the offer changed meanwhile; look at it again")]
    Changed,
    #[error("there is no such team")]
    NoTeam,
    #[error("repository error: {0}")]
    Repository(#[from] RepositoryError),
}

fn no_plan(payment_due: &bool) -> &'static str {
    match *payment_due {
        true => {
            "the last payment for your own plan did not go through; once it is paid you can accept"
        }
        false => {
            "a team's owner needs an active Business or Enterprise plan of their own; once you \
             have one you can accept"
        }
    }
}

/// What the receiver of an offer is mailed. It holds no token: accepting is
/// the signed-in member's own act.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferMail {
    pub tenant_id: TenantId,
    pub team_name: String,
    pub to_user_id: String,
    pub expires_at: DateTime<Utc>,
}

/// Delivers an offer's mail to its receiver.
#[async_trait]
pub trait OfferMailer: Send + Sync {
    /// `Ok` only once the mail is handed over. The error is for this node's
    /// log.
    async fn send(&self, mail: &OfferMail) -> Result<(), String>;
}

/// An offer just made, and whether its receiver was mailed.
#[derive(Debug, Clone)]
pub struct Offered {
    pub offer: OwnershipOffer,
    pub mailed: bool,
}

/// What the receiver takes on, as it is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferTerms {
    /// The tier the team will have; `None` while the receiver has no plan
    /// that pays for one. The seats are then not known either: how many a
    /// plan includes depends on it.
    pub team_tier: Option<TenantTier>,
    /// Whether the receiver has such a plan whose payment failed.
    pub payment_due: bool,
    pub members: u32,
    /// This team's seats beyond the included ones.
    pub extra_seats: Option<u32>,
    /// All extra seats the receiver's subscription is then billed for: this
    /// team's and those of the teams they own already.
    pub seats_billed: Option<u32>,
}

/// The offer as its Owner or its receiver sees it.
#[derive(Debug, Clone)]
pub struct OwnershipView {
    pub offer: OwnershipOffer,
    /// For the receiver alone.
    pub terms: Option<OfferTerms>,
}

/// A person's own subscription, as far as it can pay for a team.
struct OwnPlan {
    tier: Option<TenantTier>,
    payment_due: bool,
}

pub struct OwnershipTransferService {
    /// [`HANDED_OVER`], unless a caller switched it.
    on: bool,
    offers: Arc<dyn OwnershipOfferRepository>,
    teams: Arc<dyn TeamRepository>,
    memberships: Arc<dyn MembershipRepository>,
    billing: Arc<dyn BillingRepository>,
    /// Recomputes the members' tiers, which follow the new owner's plan.
    tiers: Option<Arc<dyn EffectiveTierService>>,
    /// `None` on a node that knows no web client: offers are made and nobody
    /// is mailed.
    mailer: Option<Arc<dyn OfferMailer>>,
    event_bus: Arc<EventBus>,
}

impl OwnershipTransferService {
    pub fn new(
        offers: Arc<dyn OwnershipOfferRepository>,
        teams: Arc<dyn TeamRepository>,
        memberships: Arc<dyn MembershipRepository>,
        billing: Arc<dyn BillingRepository>,
        tiers: Option<Arc<dyn EffectiveTierService>>,
        mailer: Option<Arc<dyn OfferMailer>>,
        event_bus: Arc<EventBus>,
    ) -> Self {
        Self {
            on: HANDED_OVER,
            offers,
            teams,
            memberships,
            billing,
            tiers,
            mailer,
            event_bus,
        }
    }

    /// The same service with handovers switched on or off.
    pub fn switched(mut self, on: bool) -> Self {
        self.on = on;
        self
    }

    fn available(&self) -> Result<(), OwnershipError> {
        match self.on {
            true => Ok(()),
            false => Err(OwnershipError::NotAvailable),
        }
    }

    /// The Owner offers the team to another active member. An offer that
    /// waits is replaced. The receiver is mailed; a mail that fails leaves
    /// the offer as it is, and the Owner is told.
    pub async fn offer(
        &self,
        team_id: &TeamId,
        caller: &str,
        to_user_id: &str,
    ) -> Result<Offered, OwnershipError> {
        self.available()?;
        let team = self.team_of_owner(team_id, caller).await?;
        active(&team)?;
        if to_user_id == caller
            || !self
                .memberships
                .is_active_member(to_user_id, team_id)
                .await?
        {
            return Err(OwnershipError::NotAMember);
        }
        let now = Utc::now();
        self.lapse(now).await?;
        let offer = OwnershipOffer::new(*team_id, caller, to_user_id, now);
        let replaced = self
            .offers
            .offer(&offer)
            .await?
            .ok_or(OwnershipError::Changed)?;
        for earlier in &replaced {
            self.tell_closed(earlier, OfferStatus::Replaced, Some(caller), now);
        }
        self.event_bus
            .publish_team_event(TeamEvent::OwnershipOffered {
                offer_id: offer.id,
                team_id: *team_id,
                from_user_id: offer.from_user_id.clone(),
                to_user_id: offer.to_user_id.clone(),
                offered_at: offer.offered_at,
            });
        let mailed = self.mail(&team, &offer).await;
        Ok(Offered { offer, mailed })
    }

    /// The Owner takes back the offer that waits.
    pub async fn withdraw(&self, team_id: &TeamId, caller: &str) -> Result<(), OwnershipError> {
        self.team_of_owner(team_id, caller).await?;
        self.lapse(Utc::now()).await?;
        let offer = self
            .offers
            .latest(team_id)
            .await?
            .filter(|offer| offer.status == OfferStatus::Pending)
            .ok_or(OwnershipError::NoOffer)?;
        self.close(&offer, OfferStatus::Withdrawn, caller).await
    }

    /// The receiver says no.
    pub async fn decline(&self, team_id: &TeamId, caller: &str) -> Result<(), OwnershipError> {
        let offer = self.waiting_for(team_id, caller).await?;
        self.close(&offer, OfferStatus::Declined, caller).await
    }

    /// The receiver takes the team, and its bills from today. Answers the
    /// offer as accepted.
    pub async fn accept(
        &self,
        team_id: &TeamId,
        caller: &str,
    ) -> Result<OwnershipOffer, OwnershipError> {
        self.available()?;
        let team = self.team(team_id).await?;
        active(&team)?;
        let mut offer = self.waiting_for(team_id, caller).await?;
        let plan = self.own_plan(caller).await?;
        if plan.tier.is_none() {
            return Err(OwnershipError::NoPlan {
                payment_due: plan.payment_due,
            });
        }
        if !self.offers.accept(&offer).await? {
            return Err(OwnershipError::Changed);
        }
        let now = Utc::now();
        offer.status = OfferStatus::Accepted;
        offer.closed_at = Some(now);
        self.event_bus
            .publish_team_event(TeamEvent::OwnershipTransferred {
                offer_id: offer.id,
                team_id: *team_id,
                from_user_id: offer.from_user_id.clone(),
                to_user_id: offer.to_user_id.clone(),
                transferred_at: now,
            });
        // The team is handed over by now. The recompute reports by itself
        // whose claims it could not write.
        if let Some(tiers) = &self.tiers {
            if let Err(e) = tiers.recompute_for_team(team_id).await {
                tracing::warn!(error = %e, team_id = %team_id, "a team was handed over, but not every member's tier followed");
            }
        }
        Ok(offer)
    }

    /// The Owner sees the last offer and how it ended; the receiver the one
    /// that waits for them, with what they take on. Anybody else sees none.
    pub async fn view(
        &self,
        team_id: &TeamId,
        caller: &str,
    ) -> Result<Option<OwnershipView>, OwnershipError> {
        self.available()?;
        let team = self.team(team_id).await?;
        let now = Utc::now();
        self.lapse(now).await?;
        let Some(offer) = self.offers.latest(team_id).await? else {
            return Ok(None);
        };
        if offer.waits_for(caller, now) {
            let terms = Some(self.terms(&team, caller).await?);
            return Ok(Some(OwnershipView { offer, terms }));
        }
        // An accepted offer is the former owner's story, not the new one's.
        let owners = team.owner_user_id == caller && offer.from_user_id == caller;
        Ok(owners.then_some(OwnershipView { offer, terms: None }))
    }

    /// End every offer that waited past its time, with an event for each;
    /// how many there were.
    pub async fn lapse(&self, now: DateTime<Utc>) -> Result<usize, OwnershipError> {
        let lapsed = self.offers.lapse(now).await?;
        for offer in &lapsed {
            self.tell_closed(offer, OfferStatus::Lapsed, None, offer.expires_at);
        }
        Ok(lapsed.len())
    }

    async fn team(&self, team_id: &TeamId) -> Result<Team, OwnershipError> {
        self.teams
            .find_by_id(team_id)
            .await?
            .ok_or(OwnershipError::NoTeam)
    }

    async fn team_of_owner(&self, team_id: &TeamId, caller: &str) -> Result<Team, OwnershipError> {
        let team = self.team(team_id).await?;
        match team.owner_user_id == caller {
            true => Ok(team),
            false => Err(OwnershipError::NotOwner),
        }
    }

    /// The offer that waits for `caller`'s answer.
    async fn waiting_for(
        &self,
        team_id: &TeamId,
        caller: &str,
    ) -> Result<OwnershipOffer, OwnershipError> {
        let now = Utc::now();
        self.lapse(now).await?;
        self.offers
            .latest(team_id)
            .await?
            .filter(|offer| offer.waits_for(caller, now))
            .ok_or(OwnershipError::NoOffer)
    }

    async fn close(
        &self,
        offer: &OwnershipOffer,
        outcome: OfferStatus,
        by: &str,
    ) -> Result<(), OwnershipError> {
        if !self.offers.close(offer.id, outcome).await? {
            return Err(OwnershipError::Changed);
        }
        self.tell_closed(offer, outcome, Some(by), Utc::now());
        Ok(())
    }

    fn tell_closed(
        &self,
        offer: &OwnershipOffer,
        outcome: OfferStatus,
        by: Option<&str>,
        at: DateTime<Utc>,
    ) {
        self.event_bus
            .publish_team_event(TeamEvent::OwnershipOfferClosed {
                offer_id: offer.id,
                team_id: offer.team_id,
                to_user_id: offer.to_user_id.clone(),
                outcome,
                closed_by: by.map(str::to_string),
                closed_at: at,
            });
    }

    async fn mail(&self, team: &Team, offer: &OwnershipOffer) -> bool {
        let Some(mailer) = &self.mailer else {
            return false;
        };
        let mail = OfferMail {
            tenant_id: team.tenant_id.clone(),
            team_name: team.display_name.clone(),
            to_user_id: offer.to_user_id.clone(),
            expires_at: offer.expires_at,
        };
        match mailer.send(&mail).await {
            Ok(()) => true,
            Err(reason) => {
                tracing::warn!(%reason, team_id = %team.id, "the mail of a team's offer was not sent; the offer waits");
                false
            }
        }
    }

    /// The person's own subscription: never a tier another team gives them,
    /// and not one whose payment failed.
    async fn own_plan(&self, user_id: &str) -> Result<OwnPlan, OwnershipError> {
        // Who has no person's id has no subscription of their own.
        let sub = match TenantId::for_consumer_user(user_id) {
            Ok(own) => self.billing.get_subscription(&own).await?,
            Err(_) => None,
        };
        let sub = sub.filter(|sub| sub.tier.allows_colony());
        Ok(OwnPlan {
            payment_due: sub
                .as_ref()
                .is_some_and(|sub| sub.status == SubscriptionStatus::PastDue),
            tier: sub
                .filter(|sub| sub.status.is_active_or_trialing())
                .map(|sub| sub.tier),
        })
    }

    async fn terms(&self, team: &Team, receiver: &str) -> Result<OfferTerms, OwnershipError> {
        let plan = self.own_plan(receiver).await?;
        let members = self.memberships.count_active(&team.id).await?;
        let Some(tier) = plan.tier else {
            return Ok(OfferTerms {
                team_tier: None,
                payment_due: plan.payment_due,
                members,
                extra_seats: None,
                seats_billed: None,
            });
        };
        let mut others = Vec::new();
        for other in self.teams.find_by_owner(receiver).await? {
            let count = self.memberships.count_active(&other.id).await?;
            others.push((other.tenant_id, count));
        }
        let extra = |count: u32| count.saturating_sub(tier.included_seats());
        let of_others = teams_their_owner_pays_for(self.billing.as_ref(), &others)
            .await?
            .into_iter()
            .fold(0u32, |sum, count| sum.saturating_add(extra(count)));
        // A plan given by hand stays with the team.
        let given = self.billing.given_plan(&team.tenant_id).await?;
        Ok(OfferTerms {
            team_tier: Some(given.map_or(tier, |given| given.tier.max(tier))),
            payment_due: false,
            members,
            extra_seats: Some(extra(members)),
            seats_billed: Some(extra(members).saturating_add(of_others)),
        })
    }
}

fn active(team: &Team) -> Result<(), OwnershipError> {
    match team.status {
        TeamStatus::Active => Ok(()),
        TeamStatus::Suspended => Err(OwnershipError::Suspended),
    }
}
