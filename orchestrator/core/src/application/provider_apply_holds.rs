// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! One apply at a time on a provider's server (ADR-157 E3).
//!
//! A host keeps its applies apart itself. A provider cannot: the calls of an
//! apply go out from the member that runs it. So an apply holds the
//! registration's server for its workspace, in the store the members share,
//! before its first call. It renews the hold while it runs and lets go when it
//! is done. A member that is gone renews nothing, and its hold ends with the
//! lease. An apply that cannot renew in time stops before the lease ends, so
//! that two never run together.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::Instant;
use uuid::Uuid;

use crate::domain::shared_kernel::TenantId;

/// How an apply is named to the one that waits for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyName {
    pub id: Uuid,
    pub state: String,
    pub version: i32,
}

/// The answer to [`ProviderApplyHolds::take`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Taken {
    Yes,
    HeldBy(ApplyName),
}

/// Who applies to which provider's server now, as all members see it.
#[async_trait::async_trait]
pub trait ProviderApplyHolds: Send + Sync {
    /// Hold `server` of `tenant` for `name` until `lease` has passed, unless
    /// another apply's hold has not ended.
    async fn take(
        &self,
        tenant: &TenantId,
        server: &str,
        name: &ApplyName,
        lease: Duration,
    ) -> anyhow::Result<Taken>;
    /// Hold it for another `lease` from now: false when the apply `id` no
    /// longer holds it.
    async fn renew(
        &self,
        tenant: &TenantId,
        server: &str,
        id: Uuid,
        lease: Duration,
    ) -> anyhow::Result<bool>;
    /// Let go, if the apply `id` still holds it.
    async fn release(&self, tenant: &TenantId, server: &str, id: Uuid) -> anyhow::Result<()>;
}

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// How long an apply waits for the one before it.
    pub wait: Duration,
    /// How often a waiting apply tries again.
    pub again: Duration,
    /// How long a hold lasts when nobody renews it.
    pub lease: Duration,
    /// How often a running apply renews its hold.
    pub renew: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            wait: Duration::from_secs(60),
            again: Duration::from_secs(1),
            lease: Duration::from_secs(60),
            renew: Duration::from_secs(10),
        }
    }
}

/// The report of `work`, an apply named `name` to `server`, which runs only
/// while it holds the server. When another apply does not let go in time,
/// nothing is sent, and the report names that apply.
pub async fn one_at_a_time(
    holds: &dyn ProviderApplyHolds,
    tenant: &TenantId,
    server: &str,
    name: &ApplyName,
    timing: Timing,
    work: impl Future<Output = Value>,
) -> Value {
    let until = Instant::now() + timing.wait;
    let mut renewed = loop {
        let asked = Instant::now();
        match holds.take(tenant, server, name, timing.lease).await {
            Ok(Taken::Yes) => break asked,
            Ok(Taken::HeldBy(first)) if Instant::now() >= until => {
                let mut report = stopped(
                    name,
                    format!(
                        "another apply, {} version {} ({}), is still changing this provider; \
                         nothing was changed",
                        first.state, first.version, first.id
                    ),
                );
                report["busy"] =
                    json!({ "id": first.id, "state": first.state, "version": first.version });
                return report;
            }
            Ok(Taken::HeldBy(_)) => tokio::time::sleep(timing.again).await,
            Err(e) => {
                tracing::warn!(error = %e, server, "provider apply: no hold could be taken");
                return stopped(
                    name,
                    "cannot tell whether another apply is changing this provider; nothing was \
                     changed"
                        .to_string(),
                );
            }
        }
    };
    tokio::pin!(work);
    let report = loop {
        tokio::select! {
            report = &mut work => break Some(report),
            () = tokio::time::sleep(timing.renew) => {}
        }
        let asked = Instant::now();
        let answer = tokio::time::timeout(
            timing.renew,
            holds.renew(tenant, server, name.id, timing.lease),
        )
        .await;
        match answer {
            Ok(Ok(true)) => renewed = asked,
            Ok(Ok(false)) => break None,
            // Unknown: go on while there is time for two more tries.
            _ if renewed.elapsed() + timing.renew * 3 < timing.lease => {}
            _ => break None,
        }
    };
    let Some(report) = report else {
        return stopped(
            name,
            "stopped: this apply could no longer be sure that it is the only one on this \
             provider. Part of it may have been changed; plan again to see what is left"
                .to_string(),
        );
    };
    if let Err(e) = holds.release(tenant, server, name.id).await {
        tracing::warn!(error = %e, server, "provider apply: the hold ends with its lease");
    }
    report
}

fn stopped(name: &ApplyName, words: String) -> Value {
    json!({
        "name": name.state, "version": name.version, "check": false,
        "changed": 0, "failed": 1,
        "resources": [{ "id": "provider", "status": "failed", "diff": words }],
    })
}

/// The holds of one process, for tests and an orchestrator with no database.
#[derive(Default)]
pub struct InMemoryProviderApplyHolds {
    held: parking_lot::Mutex<HashMap<(String, String), (ApplyName, Instant)>>,
}

fn key(tenant: &TenantId, server: &str) -> (String, String) {
    (tenant.as_str().to_string(), server.to_string())
}

#[async_trait::async_trait]
impl ProviderApplyHolds for InMemoryProviderApplyHolds {
    async fn take(
        &self,
        tenant: &TenantId,
        server: &str,
        name: &ApplyName,
        lease: Duration,
    ) -> anyhow::Result<Taken> {
        let now = Instant::now();
        let mut held = self.held.lock();
        if let Some((first, until)) = held.get(&key(tenant, server)) {
            if *until > now && first.id != name.id {
                return Ok(Taken::HeldBy(first.clone()));
            }
        }
        held.insert(key(tenant, server), (name.clone(), now + lease));
        Ok(Taken::Yes)
    }

    async fn renew(
        &self,
        tenant: &TenantId,
        server: &str,
        id: Uuid,
        lease: Duration,
    ) -> anyhow::Result<bool> {
        let now = Instant::now();
        let mut held = self.held.lock();
        let Some((name, until)) = held.get_mut(&key(tenant, server)) else {
            return Ok(false);
        };
        if name.id != id || *until <= now {
            return Ok(false);
        }
        *until = now + lease;
        Ok(true)
    }

    async fn release(&self, tenant: &TenantId, server: &str, id: Uuid) -> anyhow::Result<()> {
        let mut held = self.held.lock();
        if held
            .get(&key(tenant, server))
            .is_some_and(|(name, _)| name.id == id)
        {
            held.remove(&key(tenant, server));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
