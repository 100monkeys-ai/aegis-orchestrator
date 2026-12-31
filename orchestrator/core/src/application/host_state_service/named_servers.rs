// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An apply whose state names its servers, by an id or by `spec.host_vars`:
//! they are meant to run the same, so while one of them is away none is
//! changed (AEGIS ADR-157). An apply to all machines, a group or a selector
//! goes on without those that are away.

use super::*;
use crate::application::edge::fleet::resolver::NamedHost;

/// How long an apply waits for a server that nothing reaches. An edge that
/// only restarts is back within a minute or two.
const AWAY_LIMIT: Duration = Duration::from_secs(300);
/// How often it looks meanwhile.
const AWAY_POLL: Duration = Duration::from_secs(5);

impl HostStateService {
    /// The hosts an apply of `state` is for. Refused, with nothing sent, when
    /// it names a server that stays away for [`AWAY_LIMIT`], or when another
    /// version became active while it waited.
    pub(super) async fn targets_of_apply(
        &self,
        tenant: &TenantId,
        state: &HostState,
    ) -> Result<Vec<ResolvedHost>, HostStateError> {
        let spec = &state.manifest.spec;
        if spec.host_vars.is_empty() && !matches!(spec.target, EdgeTarget::Node(_)) {
            return self.targets_of(tenant, &spec.target).await;
        }
        let limit = tokio::time::Instant::now() + AWAY_LIMIT;
        let mut waited = false;
        let named = loop {
            let named = self
                .resolver
                .named_hosts(tenant, &spec.target)
                .await
                .map_err(|e| HostStateError::NoTargets(e.to_string()))?;
            // No wait helps a server the state has no values for.
            for host in &named {
                let id = host.id.to_string();
                if !spec.host_vars.is_empty() && !spec.host_vars.contains_key(&id) {
                    return Err(per_host::no_values(&id));
                }
            }
            if named.iter().all(|host| host.reached.is_some()) {
                break named;
            }
            if tokio::time::Instant::now() >= limit {
                return Err(self.still_away(tenant, &spec.target, &named).await);
            }
            waited = true;
            tokio::time::sleep(AWAY_POLL).await;
        };
        if named.is_empty() {
            return self.targets_of(tenant, &spec.target).await;
        }
        if waited {
            let active = self.get(tenant, &state.name).await?;
            let begun = HostStatePin::of(state);
            begun.check(&active).map_err(HostStateError::Moved)?;
        }
        Ok(named.into_iter().filter_map(|host| host.reached).collect())
    }

    /// The refusal that names each server of `named` that is still away, with
    /// what was tried or would help.
    async fn still_away(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
        named: &[NamedHost],
    ) -> HostStateError {
        let mut away = Vec::new();
        for host in named.iter().filter(|host| host.reached.is_none()) {
            // A target may name a host by a spoke of it, and the help is
            // about that spoke then.
            let asked = match target {
                EdgeTarget::Node(id) => id,
                _ => &host.id,
            };
            let mut told = format!("{} ({})", host.name, host.id);
            if let Some(help) = self.other_way(tenant, asked).await {
                told.push_str(&format!(", {help}"));
            }
            away.push(told);
        }
        HostStateError::Unavailable(format!(
            "nothing was applied on any server: after {} seconds nothing reaches {}",
            AWAY_LIMIT.as_secs(),
            away.join("; ")
        ))
    }
}
