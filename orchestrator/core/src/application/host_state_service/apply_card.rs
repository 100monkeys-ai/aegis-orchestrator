// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a person reads before an apply (AEGIS ADR-151): the hosts it would
//! reach now and the secrets its resources use. The stored call carries the
//! hosts, and the approved apply reaches those and no other.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{HostStateError, HostStateService};
use crate::application::edge::fleet::resolver::{NamedHost, ResolvedHost};
use crate::domain::host_state::HostStateSpec;
use crate::domain::shared_kernel::{NodeId, TenantId};
use crate::domain::tool_approval::SUMMARY_ARGUMENT_CHARS;

/// How much of one name, and of one line, a card shows.
const NAME_CHARS: usize = 80;
const LINE_CHARS: usize = 400;

/// One host an apply's card named, as the stored call carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedHost {
    pub id: NodeId,
    /// When its edge was enrolled; an edge enrolled again may be another
    /// machine. None for a spoke that runs no edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrolled_at: Option<DateTime<Utc>>,
    /// The spokes that led to it. One registered since has another id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spokes: Vec<ApprovedSpoke>,
}

/// One spoke that led to a host, through its hub as it was then: the hub is
/// sent the state, its secrets and the spoke's key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedSpoke {
    pub id: NodeId,
    pub hub: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_enrolled_at: Option<DateTime<Utc>>,
}

impl ApprovedHost {
    fn covers(&self, target: &ResolvedHost, enrolled: &HashMap<NodeId, DateTime<Utc>>) -> bool {
        let then = match target {
            ResolvedHost::Daemon(id) if self.id == *id => self.enrolled_at.as_ref(),
            ResolvedHost::Daemon(_) => None,
            ResolvedHost::Spoke(spoke) => self
                .spokes
                .iter()
                .find(|s| s.id == spoke.id && s.hub == spoke.hub)
                .and_then(|s| s.hub_enrolled_at.as_ref()),
        };
        then.is_some() && then == enrolled.get(&target.edge())
    }

    /// Whether one of `ids`, hosts of a run, is this host: by its own id or by
    /// a spoke that led to it.
    pub(super) fn is_among(&self, ids: &[String]) -> bool {
        let named = |id: &NodeId| ids.contains(&id.to_string());
        named(&self.id) || self.spokes.iter().any(|s| named(&s.id))
    }

    /// Whether the card named `target`, whatever happened to its edge since.
    fn names(&self, target: &ResolvedHost) -> bool {
        match target {
            ResolvedHost::Daemon(id) => self.id == *id,
            ResolvedHost::Spoke(spoke) => self.spokes.iter().any(|s| s.id == spoke.id),
        }
    }
}

/// The card of an apply: two texts its person reads, and the hosts its yes
/// is for.
#[derive(Debug, Clone)]
pub struct ApplyCard {
    /// How many hosts, then one line for each, as many as the gate shows.
    pub hosts: String,
    /// The same for each secret: its name and its place, never its value.
    pub secrets: String,
    pub approved: Vec<ApprovedHost>,
}

impl HostStateService {
    /// The card of an apply of `spec` as its target stands now. Refused when
    /// the target names no host, so nobody is asked about nothing.
    pub async fn apply_card(
        &self,
        tenant: &TenantId,
        spec: &HostStateSpec,
    ) -> Result<ApplyCard, HostStateError> {
        let named = self
            .resolver
            .named_hosts(tenant, &spec.target)
            .await
            .map_err(|e| HostStateError::NoTargets(e.to_string()))?;
        if named.is_empty() {
            return Err(HostStateError::NoTargets(
                "it names no host, so there is nothing to approve".into(),
            ));
        }
        let enrolled = self
            .resolver
            .enrolments(tenant)
            .await
            .map_err(|e| HostStateError::NoTargets(e.to_string()))?;
        let hosts: Vec<String> = named.iter().map(|host| self.host_line(host)).collect();
        let secrets: Vec<String> = spec
            .secret_uses()
            .into_iter()
            .map(|(name, place, users)| {
                let users = if users.is_empty() {
                    "no resource".to_string()
                } else {
                    users.join(", ")
                };
                let (name, place) = (cut(name, NAME_CHARS), cut(place, LINE_CHARS / 2));
                one_line(&format!("{name} ({place}): used by {users}"))
            })
            .collect();
        Ok(ApplyCard {
            hosts: counted("host", &hosts),
            secrets: if secrets.is_empty() {
                "none".into()
            } else {
                counted("secret", &secrets)
            },
            approved: named
                .iter()
                .map(|host| ApprovedHost {
                    id: host.id,
                    enrolled_at: host.enrolled_at,
                    spokes: host
                        .spokes
                        .iter()
                        .map(|s| ApprovedSpoke {
                            id: s.id,
                            hub: s.hub,
                            hub_enrolled_at: enrolled.get(&s.hub).copied(),
                        })
                        .collect(),
                })
                .collect(),
        })
    }

    fn host_line(&self, host: &NamedHost) -> String {
        let mut line = format!("{} ({})", cut(&host.name, NAME_CHARS), host.id);
        if host.enrolled_at.is_some() && !self.resolver.registry().is_connected(&host.id) {
            line.push_str("; its own edge is away");
        }
        match &host.reached {
            Some(ResolvedHost::Spoke(spoke)) => {
                line.push_str(&format!("; reached over SSH through hub {}", spoke.hub));
            }
            Some(ResolvedHost::Daemon(_)) => {}
            None => line.push_str("; away: nothing reaches it now"),
        }
        if !host.spokes.is_empty() {
            let spokes = host.spokes.iter();
            let spokes: Vec<String> = spokes
                .map(|s| format!("{} ({}) on hub {}", cut(&s.name, NAME_CHARS), s.id, s.hub))
                .collect();
            line.push_str(&format!("; spokes: {}", spokes.join(", ")));
        }
        one_line(&line)
    }

    /// `targets` without those that `card` did not name, and those, each
    /// with the reason for the run's record. All of them when the call had
    /// no card. Refused when none is left.
    pub(super) async fn only_approved(
        &self,
        tenant: &TenantId,
        targets: Vec<ResolvedHost>,
        card: Option<&[ApprovedHost]>,
    ) -> Result<(Vec<ResolvedHost>, Vec<(String, String)>), HostStateError> {
        let Some(card) = card else {
            return Ok((targets, Vec::new()));
        };
        let enrolled = self
            .resolver
            .enrolments(tenant)
            .await
            .map_err(|e| HostStateError::NoTargets(e.to_string()))?;
        let (kept, left): (Vec<_>, Vec<_>) = targets
            .into_iter()
            .partition(|t| card.iter().any(|host| host.covers(t, &enrolled)));
        let left: Vec<(String, String)> = left
            .iter()
            .map(|t| {
                let named = card.iter().any(|host| host.names(t));
                let why = match t {
                    _ if !named => "not applied: this host was not on the approval card",
                    ResolvedHost::Daemon(_) => {
                        "not applied: this host was enrolled again after the approval card was made"
                    }
                    ResolvedHost::Spoke(_) => {
                        "not applied: its hub was changed or enrolled again after the approval \
                         card was made"
                    }
                };
                (t.id().to_string(), why.to_string())
            })
            .collect();
        if kept.is_empty() {
            let left: Vec<String> = left
                .iter()
                .map(|(id, why)| format!("{id}: {why}"))
                .collect();
            return Err(HostStateError::NotApproved(format!(
                "nothing was applied: {}",
                left.join("; ")
            )));
        }
        Ok((kept, left))
    }
}

/// `lines`, each a `thing`, under a line that counts them, in as many
/// characters as the gate shows. That line also counts those left out.
fn counted(thing: &str, lines: &[String]) -> String {
    let count = match lines.len() {
        1 => format!("1 {thing}"),
        n => format!("{n} {thing}s"),
    };
    let mut fits = count.clone();
    let mut listed = String::new();
    for shown in 0..=lines.len() {
        if shown > 0 {
            listed.push('\n');
            listed.push_str(&lines[shown - 1]);
        }
        let first = match lines.len() - shown {
            0 => count.clone(),
            left => format!("{count}, {left} of them not shown here"),
        };
        if first.chars().count() + listed.chars().count() <= SUMMARY_ARGUMENT_CHARS {
            fits = format!("{first}{listed}");
        } else if listed.chars().count() > SUMMARY_ARGUMENT_CHARS {
            break;
        }
    }
    fits
}

/// `text`, or its first `max` characters with a sign that more follows.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max - 1).collect();
    format!("{kept}…")
}

/// `text` on one line, cut when it is long: a name is whatever its owner wrote, and must not read
/// as a line of its own.
fn one_line(text: &str) -> String {
    let breaks =
        |c: char| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    cut(&text.replace(breaks, " "), LINE_CHARS)
}
