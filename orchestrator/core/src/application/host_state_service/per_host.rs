// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One host state for several hosts, each with its own values (ADR-157
//! Update `values-per-server-2026-12-23`).

use super::*;

/// The hosts a run is for, and those it leaves out, each with the reason.
pub(super) type Reached = (Vec<ResolvedHost>, Vec<(String, String)>);

/// The id `spec.host_vars` names a host by, however it is reached: its edge
/// daemon's, or the spoke's own when it runs none.
pub(super) fn vars_key(host: &ResolvedHost) -> String {
    match host {
        ResolvedHost::Daemon(id) => id.to_string(),
        ResolvedHost::Spoke(spoke) => spoke.daemon.unwrap_or(spoke.id).to_string(),
    }
}

/// What one host is sent, and the secrets in it.
pub(super) type Prepared = (Value, BTreeMap<String, String>);

pub(super) fn no_values(host: &str) -> HostStateError {
    HostStateError::Invalid(vec![format!(
        "spec.host_vars has no entry for {host}, which the state targets; nothing was sent"
    )])
}

/// Add what the plan of one host compared to `all`, once for the hosts where
/// the same differs from the same version.
fn add_compared(all: &mut Vec<ComparedVersion>, of_one: Vec<ComparedVersion>) {
    for one in of_one {
        let same = all.iter_mut().find(|c| {
            c.version == one.version
                && c.not_compared == one.not_compared
                && c.resources == one.resources
        });
        match same {
            Some(same) => same.hosts.extend(one.hosts),
            None => all.push(one),
        }
    }
}

impl HostStateService {
    /// `spec` as `host` is given it.
    pub(super) fn spec_for(
        spec: &HostStateSpec,
        host: &ResolvedHost,
    ) -> Result<HostStateSpec, HostStateError> {
        let host = vars_key(host);
        spec.for_host(&host).ok_or_else(|| no_values(&host))
    }

    /// The `state` argument of an apply's `host.apply`, which waits for each
    /// pod and says what a host may tell of each resource. A person approved
    /// it, so its lines may be named.
    pub(super) fn sent_by_an_apply(
        &self,
        spec: &HostStateSpec,
        secrets: &BTreeMap<String, String>,
    ) -> Value {
        let rendered = spec.apply_state(secrets, &self.platform);
        let mut state = crate::domain::pod_health::with_waits(rendered);
        spec.mark_for_report(&mut state, secrets, true);
        state
    }

    /// What an apply of `spec` sends each of `targets`, by [`vars_key`]: all
    /// of it rendered and every secret read before the first host is touched.
    pub(super) async fn prepare(
        &self,
        tenant: &TenantId,
        spec: &HostStateSpec,
        targets: &[ResolvedHost],
    ) -> Result<BTreeMap<String, Prepared>, HostStateError> {
        let mut prepared = BTreeMap::new();
        if spec.host_vars.is_empty() {
            let secrets = self.read_secrets(tenant, spec).await?;
            let state = self.sent_by_an_apply(spec, &secrets);
            for target in targets {
                prepared.insert(vars_key(target), (state.clone(), secrets.clone()));
            }
            return Ok(prepared);
        }
        let mut specs = Vec::new();
        for target in targets {
            specs.push((vars_key(target), Self::spec_for(spec, target)?));
        }
        for (host, spec) in specs {
            let secrets = self.read_secrets(tenant, &spec).await?;
            prepared.insert(host, (self.sent_by_an_apply(&spec, &secrets), secrets));
        }
        Ok(prepared)
    }

    /// The values of every secret `spec` names for any host, to scrub them
    /// from what hosts answer.
    pub(super) async fn known_secrets(
        &self,
        tenant: &TenantId,
        spec: &HostStateSpec,
    ) -> Result<BTreeMap<String, String>, HostStateError> {
        if spec.host_vars.is_empty() {
            return self.read_secrets(tenant, spec).await;
        }
        let mut known = BTreeMap::new();
        for host in spec.host_vars.keys() {
            let Some(own) = spec.for_host(host) else {
                continue;
            };
            for (name, value) in self.read_secrets(tenant, &own).await? {
                known.insert(format!("{name} of {host}"), value);
            }
        }
        Ok(known)
    }

    /// Plan or apply `state`, whose hosts have values of their own, host by
    /// host. An apply stops at the first host that fails. `proposed` is as
    /// [`Self::run_state`] takes it.
    pub(super) async fn run_each(
        &self,
        tenant: &TenantId,
        state: &HostState,
        (targets, mut skipped): Reached,
        check: bool,
        principal: &HostStatePrincipal,
        proposed: Option<BTreeMap<String, String>>,
    ) -> Result<HostStateRun, HostStateError> {
        let spec = &state.manifest.spec;
        if !check {
            self.refuse_own_host(&format!("host state {}", state.name), &targets)?;
        }
        self.check_platform_values(spec)?;
        for target in &targets {
            Self::spec_for(spec, target)?;
        }
        if proposed.is_none() {
            self.prepare(tenant, spec, &targets).await?;
        }
        let mut hosts: Vec<HostRun> = Vec::new();
        let mut last = None;
        let mut compared = Vec::new();
        for target in targets {
            let host = target.id().to_string();
            if !check && hosts.iter().any(|h| !h.ok) {
                skipped.push((host, "not reached: an earlier host failed".to_string()));
                continue;
            }
            let mut own = state.clone();
            own.manifest.spec = Self::spec_for(spec, &target)?;
            let reached = (vec![target], Vec::new());
            match self
                .run_over(tenant, own, reached, check, principal, proposed.clone())
                .await
            {
                Ok(mut run) => {
                    hosts.append(&mut run.hosts);
                    add_compared(&mut compared, std::mem::take(&mut run.compared));
                    if check {
                        skipped.append(&mut run.skipped);
                    }
                    // An apply does not pass over a host it did not reach.
                    hosts.extend(run.skipped.drain(..).map(|(host, why)| HostRun {
                        node_id: host,
                        ok: false,
                        error: Some(format!("not reached: {why}")),
                        ..HostRun::default()
                    }));
                    last = Some(run);
                }
                Err(e) => hosts.push(HostRun {
                    node_id: host,
                    ok: false,
                    error: Some(e.to_string()),
                    ..HostRun::default()
                }),
            }
        }
        let all = summarise(state, check, FleetCommandId::default(), hosts, skipped);
        Ok(match last {
            Some(run) => HostStateRun {
                fleet_command_id: run.fleet_command_id,
                compared,
                ..all
            },
            None => all,
        })
    }
}
