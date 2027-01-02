// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a person reads before a fleet call or a daemon release: the hosts it
//! would reach now. The stored call carries them, and the approved call
//! reaches those and no other (AEGIS ADR-117). A call that waited for nobody
//! has no card and reaches what its target names when it runs.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};

use super::apply_card::{approved, counted, host_line, ApprovedHost};
use crate::application::edge::fleet::resolver::{
    goes_through_a_hub, EdgeFleetResolver, FleetReach, NamedHost, ResolvedHost, Unreached,
};
use crate::domain::edge::{EdgeRouterError, EdgeTarget};
use crate::domain::shared_kernel::{NodeId, TenantId};

const NOT_ON_CARD: &str = "not sent: this host was not on the approval card";
const ENROLLED_SINCE: &str =
    "not sent: its edge was enrolled, or enrolled again, after the approval card was made";
const HUB_CHANGED: &str =
    "not sent: its hub was changed or enrolled again after the approval card was made";
const LEFT: &str = "not sent: the target no longer names this host";
const AWAY: &str = "not sent: nothing reaches this host now";

/// The card of a fleet call or a daemon release: the text its person reads,
/// and the hosts its yes is for.
#[derive(Debug, Clone)]
pub struct FleetCard {
    /// How many hosts, then one line for each, as many as the gate shows.
    pub hosts: String,
    pub approved: Vec<ApprovedHost>,
}

/// Why an approved fleet call reaches no host.
#[derive(Debug, Clone)]
pub enum CardRefusal {
    Unreached(Unreached),
    /// No host of the card is left. The sentence names each.
    NotApproved(String),
}

impl std::fmt::Display for CardRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreached(why) => write!(f, "{why}"),
            Self::NotApproved(why) => f.write_str(why),
        }
    }
}

impl From<EdgeRouterError> for CardRefusal {
    fn from(e: EdgeRouterError) -> Self {
        Self::Unreached(e.into())
    }
}

/// Whether `host` is one a fleet call, or else a daemon release, can name: a
/// spoke that runs no edge is no host of a fleet call.
fn is_a_host(host: &NamedHost, fleet_call: bool) -> bool {
    host.enrolled_at.is_some() || (!fleet_call && !host.spokes.is_empty())
}

/// The card of a call of `tool` on `target` as it stands now, or of a daemon
/// release when there is no tool. Refused when the target names no host, so
/// nobody is asked about nothing.
pub async fn fleet_card(
    resolver: &EdgeFleetResolver,
    tenant: &TenantId,
    target: &EdgeTarget,
    tool: Option<&str>,
) -> Result<FleetCard, String> {
    let unread = |e: EdgeRouterError| {
        format!("nobody was asked to approve this call, because its hosts are not known: {e}")
    };
    let mut named = resolver.named_hosts(tenant, target).await.map_err(unread)?;
    let enrolled = resolver.enrolments(tenant).await.map_err(unread)?;
    named.retain(|host| is_a_host(host, tool.is_some()));
    if named.is_empty() {
        return Err(
            "nobody was asked to approve this call, because it names no host of this workspace"
                .to_string(),
        );
    }
    // A tool that runs only on a host's own edge goes through no hub.
    if tool.is_some_and(|tool| !goes_through_a_hub(tool)) {
        for host in &mut named {
            if matches!(host.reached, Some(ResolvedHost::Spoke(_))) {
                host.reached = Some(ResolvedHost::Daemon(host.id));
            }
        }
    }
    let lines: Vec<String> = named.iter().map(|host| host_line(resolver, host)).collect();
    Ok(FleetCard {
        hosts: counted("host", &lines),
        approved: approved(&named, &enrolled),
    })
}

/// Why a yes to `card` is not for `target`, or `None` when it is.
pub(super) fn off_card(
    card: &[ApprovedHost],
    enrolled: &HashMap<NodeId, DateTime<Utc>>,
    target: &ResolvedHost,
) -> Option<&'static str> {
    let id = target.host();
    let Some(host) = card.iter().find(|h| h.id == id || h.names(target)) else {
        return Some(NOT_ON_CARD);
    };
    if host.enrolled_at.as_ref() != enrolled.get(&id) {
        return Some(ENROLLED_SINCE);
    }
    (!host.covers(target, enrolled)).then_some(HUB_CHANGED)
}

/// The hosts that neither run nor are among `told`, each with the reason:
/// those of `card`, and those `target` names now that are not on it.
pub(super) async fn not_told(
    resolver: &EdgeFleetResolver,
    tenant: &TenantId,
    target: &EdgeTarget,
    card: &[ApprovedHost],
    told: &HashSet<NodeId>,
    fleet_call: bool,
) -> Result<Vec<(NodeId, String)>, EdgeRouterError> {
    let named = resolver.named_hosts(tenant, target).await?;
    let named: Vec<NodeId> = named
        .iter()
        .filter(|host| is_a_host(host, fleet_call))
        .map(|host| host.id)
        .collect();
    let of_card = card.iter().filter(|host| !told.contains(&host.id));
    let mut rest: Vec<(NodeId, String)> = of_card
        .map(|host| {
            let still = named.contains(&host.id);
            (host.id, if still { AWAY } else { LEFT }.to_string())
        })
        .collect();
    let joined = named
        .into_iter()
        .filter(|id| !told.contains(id) && !card.iter().any(|host| host.id == *id));
    rest.extend(joined.map(|id| (id, NOT_ON_CARD.to_string())));
    Ok(rest)
}

/// The refusal of a call none of whose hosts is left: each with its reason.
pub(super) fn nothing_sent(left: &[(String, String)]) -> String {
    let each: Vec<String> = left
        .iter()
        .map(|(id, why)| format!("{id}: {why}"))
        .collect();
    format!("nothing was sent: {}", each.join("; "))
}

/// How `tool` reaches the hosts of `target` that `card` named, with every
/// other host and the reason it gets nothing; all of them when the call had no
/// card. Refused when none is left.
pub async fn reach_on_card(
    resolver: &EdgeFleetResolver,
    tenant: &TenantId,
    target: &EdgeTarget,
    tool: &str,
    card: Option<&[ApprovedHost]>,
) -> Result<FleetReach, CardRefusal> {
    let reach = resolver.reach(tenant, target, tool).await;
    let Some(card) = card else {
        return reach.map_err(CardRefusal::Unreached);
    };
    let mut reach = match reach {
        Ok(reach) => reach,
        // The hosts of the card are named one by one below.
        Err(e) if e.error == EdgeRouterError::NoMatchingEdges => FleetReach::default(),
        Err(e) => return Err(CardRefusal::Unreached(e)),
    };
    let enrolled = resolver.enrolments(tenant).await?;
    let mut off: Vec<(NodeId, String)> = Vec::new();
    let mut keeps = |target: ResolvedHost| match off_card(card, &enrolled, &target) {
        Some(why) => {
            off.push((target.host(), why.to_string()));
            false
        }
        None => true,
    };
    reach.own.retain(|id| keeps(ResolvedHost::Daemon(*id)));
    reach
        .through
        .retain(|spoke| keeps(ResolvedHost::Spoke(Box::new(spoke.clone()))));
    for (id, why) in &mut reach.left_out {
        if !card.iter().any(|host| host.id == *id) {
            *why = NOT_ON_CARD.to_string();
        }
    }
    reach.left_out.extend(off);

    let behind_hubs = reach.through.iter().map(|s| s.daemon.unwrap_or(s.id));
    let told: HashSet<NodeId> = reach
        .own
        .iter()
        .copied()
        .chain(behind_hubs)
        .chain(reach.left_out.iter().map(|(id, _)| *id))
        .collect();
    let rest = not_told(resolver, tenant, target, card, &told, true).await?;
    reach.left_out.extend(rest);
    if reach.own.is_empty() && reach.through.is_empty() {
        let left: Vec<(String, String)> = reach
            .left_out
            .into_iter()
            .map(|(id, why)| (id.to_string(), why))
            .collect();
        return Err(CardRefusal::NotApproved(nothing_sent(&left)));
    }
    Ok(reach)
}
