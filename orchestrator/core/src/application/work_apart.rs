// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Work a tenant's own text asks for, apart from the threads that serve everybody
//!
//! A tenant writes schemas, patterns and templates, and this server works them
//! out. Such work never gives its thread back while it runs, so on a serving
//! thread it would hold up every other tenant, and no time limit around it
//! would be looked at. [`run`] gives it a thread of its own: a few at once on a
//! server and one per tenant, so that a slow text holds up only its author.
//!
//! A full stack ends the process on any thread. How deep a text goes is
//! therefore bounded before its work is given to [`run`].

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::Semaphore;

use crate::domain::shared_kernel::TenantId;

/// How many such works run at once on a server.
const AT_ONCE: usize = 4;

/// How long a caller waits for its turn.
const LONGEST_WAIT: Duration = Duration::from_secs(30);

/// Why the work was not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum NotDone {
    /// No turn came in time. Nothing was begun.
    #[error("the server is still busy with other checks; try again in a moment")]
    Busy,
    /// The work itself broke off.
    #[error("a check of the input or output broke off")]
    BrokeOff,
}

/// Do `work` for `tenant` apart from the serving threads, when it is its turn.
/// It keeps its place until it ends, also when its caller no longer waits.
pub async fn run<T, F>(tenant: &TenantId, work: F) -> Result<T, NotDone>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    static PLACES: OnceLock<Places> = OnceLock::new();
    PLACES
        .get_or_init(|| Places::new(AT_ONCE))
        .run(tenant.as_str(), LONGEST_WAIT, work)
        .await
}

struct Places {
    of_all: Arc<Semaphore>,
    /// The one place of each tenant that has work running or waiting.
    of_tenant: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl Places {
    fn new(at_once: usize) -> Self {
        Self {
            of_all: Arc::new(Semaphore::new(at_once)),
            of_tenant: Mutex::new(HashMap::new()),
        }
    }

    fn of_tenant(&self, tenant: &str) -> Arc<Semaphore> {
        let mut places = self.of_tenant.lock();
        // One that nobody runs in or waits for is held by the map alone.
        places.retain(|_, place| Arc::strong_count(place) > 1);
        places
            .entry(tenant.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(1)))
            .clone()
    }

    async fn run<T, F>(&self, tenant: &str, longest_wait: Duration, work: F) -> Result<T, NotDone>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let of_tenant = self.of_tenant(tenant);
        // The tenant's own place first: its waiting work takes no other's turn.
        let turn = async {
            let own = of_tenant.acquire_owned().await?;
            let shared = self.of_all.clone().acquire_owned().await?;
            Ok::<_, tokio::sync::AcquireError>((own, shared))
        };
        let places = tokio::time::timeout(longest_wait, turn)
            .await
            .map_err(|_| NotDone::Busy)?
            .map_err(|_| NotDone::Busy)?;
        tokio::task::spawn_blocking(move || {
            let _places = places;
            work()
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, "work apart from the serving threads broke off");
            NotDone::BrokeOff
        })
    }
}

#[cfg(test)]
#[path = "work_apart_tests.rs"]
mod tests;
