// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Comparing a deploy's text with the hosts before anyone is asked (AEGIS
//! ADR-157): a plan of the text itself, registering nothing.

use super::*;

/// What comparing a text with the hosts its target names found.
#[derive(Debug, Clone)]
pub struct Comparison {
    /// The version the text already is, when it is the active one byte for
    /// byte; none when applying it would register a version.
    pub active: Option<HostStatePin>,
    pub run: HostStateRun,
    /// The hosts the target names that the comparison did not reach.
    pub away: Vec<String>,
}

impl Comparison {
    /// Whether an apply would change nothing anywhere: the text is the
    /// active version, and every host it names was reached, was checked
    /// whole and reports no difference. Anything else is for a person.
    pub fn is_same(&self) -> bool {
        let clean = |h: &HostRun| {
            let count = |key: &str| h.report.as_ref()?.get(key)?.as_u64();
            h.ok && count("changed") == Some(0) && count("failed") == Some(0)
        };
        self.active.is_some()
            && self.away.is_empty()
            && self.run.skipped.is_empty()
            && self.run.not_checked_hosts == 0
            && !self.run.hosts.is_empty()
            && self.run.hosts.iter().all(clean)
    }
}

impl HostStateService {
    /// Compare `yaml`, a valid manifest of `name`, with the hosts it names,
    /// changing nothing and registering nothing. The active version's own
    /// text is planned as that version. Any other text was approved by
    /// nobody, so no host is sent a secret or a command of it; the active
    /// version's secrets are read only to scrub them from the hosts' reports.
    pub async fn compare(
        &self,
        tenant: &TenantId,
        name: &str,
        yaml: &str,
        principal: &HostStatePrincipal,
    ) -> Result<Comparison, HostStateError> {
        let manifest = HostStateManifest::parse(yaml).map_err(HostStateError::Invalid)?;
        let active = self.get(tenant, name).await?;
        let target = manifest.spec.target.clone();
        let (active, run) = if active.manifest_yaml == yaml {
            let pin = HostStatePin::of(&active);
            let run = self
                .run_pinned(tenant, name, true, principal, Some(&pin))
                .await?;
            (Some(pin), run)
        } else {
            let known = self.known_secrets(tenant, &active.manifest.spec).await?;
            let proposed = HostState {
                version: active.version + 1,
                manifest_yaml: yaml.to_string(),
                manifest,
                ..active
            };
            let run = self
                .run_state(tenant, proposed, true, principal, None, Some(known))
                .await?;
            (None, run)
        };
        let reached = |id: &NodeId| run.hosts.iter().any(|h| h.node_id == id.to_string());
        let away = self
            .resolver
            .named_hosts(tenant, &target)
            .await
            .map_err(|e| HostStateError::NoTargets(e.to_string()))?
            .iter()
            .filter(|h| !reached(&h.id) && !h.spokes.iter().any(|s| reached(&s.id)))
            .map(|h| h.id.to_string())
            .collect();
        Ok(Comparison { active, run, away })
    }
}
