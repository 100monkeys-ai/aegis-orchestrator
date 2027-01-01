// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An apply a person approved, and what becomes of it when the member that
//! runs it is replaced (AEGIS ADR-157): another member reads what each host
//! recorded and applies the rest. No host is sent an approved apply twice.

use super::*;
use crate::application::host_apply_handoff::approved_apply_id;

/// How often a host that is away is looked for before an apply taken up goes
/// on without it: this many of the hand-off's polls.
const AWAY_POLLS: u32 = 180;

const EARLIER_FAILED: &str = "not applied: an earlier host did not apply";
const AWAY: &str = "not applied: the host was away when another member took the apply up";
const LEFT_OUT: &str = "not applied: when the apply began, nothing reached this host, or it had \
     been enrolled again since the approval card was made";

/// What became of an approved apply whose member is gone.
#[derive(Debug)]
pub enum TakenUp {
    /// It opened no host, so nothing was sent.
    NotStarted,
    /// This node keeps no rows of applies, so nobody can say.
    NotKnown,
    /// What each host recorded, and what the hosts with no record answered
    /// when they were applied now. `stopped`: why some of those were not.
    Run {
        run: Box<HostStateRun>,
        stopped: Option<String>,
    },
}

/// Which apply an apply split by host is.
pub(super) enum ApplyAs<'a> {
    /// Its own, or the one the caller's idempotency key names.
    Call(Option<&'a str>),
    /// The one a person's approval runs: each host is opened once.
    Approved(ApprovedApply),
}

pub(super) struct ApprovedApply {
    pub(super) id: uuid::Uuid,
    /// What is left of it, when it is taken up; none when it begins now.
    pub(super) rest: Option<Rest>,
}

pub(super) struct Rest {
    /// Every host the apply began with.
    pub(super) planned: Vec<String>,
    /// Those of them with no record; no other host is sent anything.
    pub(super) left: Vec<String>,
}

impl HostStateService {
    /// [`HostStateService::run_on`] of the apply that a person's approval
    /// `approval` runs. Its rows are found again by the approval
    /// ([`HostStateService::take_up`]).
    pub async fn run_approved(
        &self,
        tenant: &TenantId,
        name: &str,
        principal: &HostStatePrincipal,
        pin: Option<&HostStatePin>,
        card: Option<&[ApprovedHost]>,
        approval: uuid::Uuid,
    ) -> Result<HostStateRun, HostStateError> {
        if self.handoff.is_none() {
            return self.run_on(tenant, name, false, principal, pin, card).await;
        }
        let this = ApplyAs::Approved(ApprovedApply {
            id: approved_apply_id(approval),
            rest: None,
        });
        self.apply_split_pinned(tenant, name, principal, this, pin, card)
            .await
    }

    /// Take up the apply of the approval `approval`, whose member is gone:
    /// read what each host recorded, wait for those under way, and apply
    /// those with no record that `card` still covers, unless a host failed,
    /// another version is active, or the step may no longer run, which
    /// `refused` says. A host with a record is sent nothing. An error is one
    /// met before everything could be told; the caller may ask again.
    pub async fn take_up(
        &self,
        tenant: &TenantId,
        principal: &HostStatePrincipal,
        approval: uuid::Uuid,
        card: Option<&[ApprovedHost]>,
        refused: Option<String>,
    ) -> Result<TakenUp, HostStateError> {
        let Some(h) = self.handoff.as_ref() else {
            return Ok(TakenUp::NotKnown);
        };
        let unavailable = |e: anyhow::Error| HostStateError::Unavailable(e.to_string());
        let id = approved_apply_id(approval);
        h.store
            .fail_lapsed(chrono::Utc::now())
            .await
            .map_err(unavailable)?;
        let rows = h.store.rows_of(id).await.map_err(unavailable)?;
        let Some(first) = rows.first() else {
            return Ok(TakenUp::NotStarted);
        };
        let (name, version) = (first.state_name.clone(), first.version);
        let planned = first.planned.clone();
        let mut done = Vec::new();
        for row in &rows {
            done.push(if row.status.finished() {
                host_run_of(row)
            } else {
                self.wait_for(h, id, &row.host).await.map_err(unavailable)?
            });
        }
        let recorded = |host: &String| done.iter().any(|run| run.node_id == *host);
        let left: Vec<String> = planned.iter().filter(|p| !recorded(p)).cloned().collect();
        let so_far = |why: &str| {
            let left = left.iter().map(|host| (host.clone(), why.to_string()));
            let left_out = card
                .unwrap_or_default()
                .iter()
                .filter(|host| !host.is_among(&planned))
                .map(|host| (host.id.to_string(), LEFT_OUT.to_string()));
            let mut run = summarise_as(
                &name,
                version,
                false,
                FleetCommandId::default(),
                done.clone(),
                left.chain(left_out).collect(),
            );
            run.apply_id = Some(id.to_string());
            run
        };
        if left.is_empty() || done.iter().any(|run| !run.ok) {
            return Ok(TakenUp::Run {
                run: Box::new(so_far(EARLIER_FAILED)),
                stopped: None,
            });
        }
        let active = match refused {
            Some(why) => Err(why),
            None => match self.get(tenant, &name).await {
                Ok(state) if state.version == version => Ok(state),
                Ok(state) => Err(format!(
                    "{name} moved from version {version} to {} before every host was applied",
                    state.version
                )),
                Err(e @ HostStateError::NotFound(_)) => Err(e.to_string()),
                Err(e) => return Err(e),
            },
        };
        let why = match active {
            Err(why) => why,
            Ok(state) => {
                self.wait_until_reached(h, tenant, &state, &left).await;
                let this = ApplyAs::Approved(ApprovedApply {
                    id,
                    rest: Some(Rest {
                        planned: planned.clone(),
                        left: left.clone(),
                    }),
                });
                let pin = HostStatePin::of(&state);
                let ran = self
                    .apply_split_pinned(tenant, &name, principal, this, Some(&pin), card)
                    .await;
                match ran {
                    Ok(now) => {
                        return Ok(TakenUp::Run {
                            run: Box::new(joined(so_far(AWAY), now, &left)),
                            stopped: None,
                        })
                    }
                    Err(e) => {
                        // Some hosts were opened before the error: their rows
                        // tell, so this is asked again.
                        let now = h.store.rows_of(id).await.map_err(unavailable)?;
                        if now.len() > rows.len() {
                            return Err(e);
                        }
                        e.to_string()
                    }
                }
            }
        };
        Ok(TakenUp::Run {
            run: Box::new(so_far(&format!("not applied: {why}"))),
            stopped: Some(why),
        })
    }

    /// Wait a while for every host of `left` to be reachable: a relay that
    /// was replaced with the member leaves its edges away for a moment.
    async fn wait_until_reached(
        &self,
        h: &Handoff,
        tenant: &TenantId,
        state: &HostState,
        left: &[String],
    ) {
        let target = &state.manifest.spec.target;
        for _ in 0..AWAY_POLLS {
            let hosts = self.resolver.resolve_hosts(tenant, target).await;
            let hosts = hosts.unwrap_or_default();
            let reached = |host: &String| hosts.iter().any(|t| t.id().to_string() == *host);
            if left.iter().all(reached) {
                return;
            }
            tokio::time::sleep(h.poll).await;
        }
    }
}

/// What an apply taken up did in all: `before`, whose hosts recorded an
/// outcome and whose skipped ones had none, and `now`, which went on with
/// `left`. A host of `left` that `now` did not come to failed: the apply had
/// begun with it.
fn joined(before: HostStateRun, now: HostStateRun, left: &[String]) -> HostStateRun {
    let ended = now.hosts.iter().any(|h| !h.ok);
    let not_applied = |host: String, why: String| HostRun {
        node_id: host,
        ok: false,
        error: Some(why),
        ..HostRun::default()
    };
    let mut hosts = before.hosts;
    hosts.extend(now.hosts);
    let mut skipped: Vec<(String, String)> = Vec::new();
    for (host, why) in now.skipped.into_iter().chain(before.skipped) {
        let told = hosts.iter().any(|h| h.node_id == host)
            || skipped.iter().any(|(named, _)| *named == host);
        if told {
            continue;
        }
        if left.contains(&host) && !ended {
            hosts.push(not_applied(host, why));
        } else {
            skipped.push((host, why));
        }
    }
    HostStateRun {
        changed_hosts: before.changed_hosts + now.changed_hosts,
        failed_hosts: hosts.iter().filter(|h| !h.ok).count(),
        hosts,
        skipped,
        ..now
    }
}
