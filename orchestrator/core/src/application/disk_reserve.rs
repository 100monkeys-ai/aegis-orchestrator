// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Keeping a server's disk reserve free of steps
//!
//! [`DiskReserveWatch`] looks at the disk every few seconds. Under the reserve
//! it records that this server takes no new step. When the space goes on
//! falling, it stops the step that holds the most, one at a time. Only the
//! containers of steps and their services are ever stopped. An image build is
//! held back and ended by its own use case, by the same measure.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;

use crate::domain::cluster::NodeId;
use crate::domain::disk_reserve::{stopped_sentence, DiskReserve};
use crate::domain::step_room::ShortOfDisk;

#[cfg(test)]
use crate::domain::disk_reserve::{DiskSpace, Space};

#[cfg(test)]
mod tests;

/// How often the disk is looked at.
const LOOKS_EVERY: Duration = Duration::from_secs(5);

/// How much less must be free than before, under the reserve, for a step to be
/// stopped.
const FALLS_BY: u64 = 256 * 1_048_576;

/// A step or service that holds less is not stopped: that would free next to
/// nothing.
const HOLDS_AT_LEAST: u64 = 1_073_741_824;

/// How long the engine has to say what each step holds.
const ENGINE_ANSWERS_WITHIN: Duration = Duration::from_secs(60);

/// How long the record has to answer. The disk is looked at again after it.
const RECORD_ANSWERS_WITHIN: Duration = Duration::from_secs(5);

/// How many stopped containers are remembered: a step's end is read seconds
/// after it was stopped.
const REMEMBERS: usize = 64;

/// A running container of a workflow step or of a step's service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepContainer {
    pub id: String,
    pub service: bool,
    pub run: String,
    pub state: String,
    /// The bytes of the files it wrote on the server's disk.
    pub holds: u64,
}

/// The containers of steps and services on this server, and no others.
#[async_trait]
pub trait StepDisk: Send + Sync {
    async fn running(&self) -> Result<Vec<StepContainer>, String>;
    /// End the container at once. `Err` when it was not running any more.
    async fn stop(&self, id: &str) -> Result<(), String>;
}

/// Why containers were stopped, for the results of their steps.
#[derive(Debug, Default)]
pub struct StoppedSteps(Mutex<VecDeque<(String, String)>>);

impl StoppedSteps {
    pub fn say(&self, container: &str, why: String) {
        let mut stopped = self.0.lock();
        if stopped.len() >= REMEMBERS {
            stopped.pop_front();
        }
        stopped.push_back((container.to_string(), why));
    }

    pub fn forget(&self, container: &str) {
        self.0.lock().retain(|(id, _)| id != container);
    }

    pub fn why(&self, container: &str) -> Option<String> {
        let stopped = self.0.lock();
        let (_, why) = stopped.iter().find(|(id, _)| id == container)?;
        Some(why.clone())
    }
}

/// Whether the space goes on falling under a reserve, from look to look.
#[derive(Debug, Default)]
struct Fall {
    /// The most that was free under the reserve since it last fell enough.
    highest: Option<u64>,
}

impl Fall {
    /// Whether `available` is so much less than before, under `reserve`, that
    /// something has to end. The next look then begins anew, so what was held
    /// is given back before anything else ends.
    fn goes_on(&mut self, reserve: &DiskReserve, available: Option<u64>) -> bool {
        let Some(free) = available.filter(|free| reserve.is_used(*free)) else {
            self.highest = None;
            return false;
        };
        let highest = self.highest.map_or(free, |highest| highest.max(free));
        let falls = highest - free >= FALLS_BY;
        self.highest = (!falls).then_some(highest);
        falls
    }
}

/// Wait, for at most `within`, until `reserve` is free again, or its disk
/// cannot be read. `false`: it was still used.
pub async fn free_within(reserve: &DiskReserve, within: Duration) -> bool {
    let free_again = async {
        let mut every = tokio::time::interval(LOOKS_EVERY);
        loop {
            every.tick().await;
            if reserve
                .available()
                .is_none_or(|free| reserve.is_free_again(free))
            {
                return;
            }
        }
    };
    tokio::time::timeout(within, free_again).await.is_ok()
}

/// Return when the space goes on falling under `reserve`.
pub async fn goes_on_falling(reserve: &DiskReserve) {
    let mut fall = Fall::default();
    let mut every = tokio::time::interval(LOOKS_EVERY);
    loop {
        every.tick().await;
        if fall.goes_on(reserve, reserve.available()) {
            return;
        }
    }
}

/// Keeps one server's disk reserve.
pub struct DiskReserveWatch {
    reserve: Arc<DiskReserve>,
    node: NodeId,
    record: Arc<dyn ShortOfDisk>,
    steps: Arc<dyn StepDisk>,
    stopped: Arc<StoppedSteps>,
    short: bool,
    /// What the record was last told.
    recorded: Option<bool>,
    fall: Fall,
}

impl DiskReserveWatch {
    pub fn new(
        reserve: Arc<DiskReserve>,
        node: NodeId,
        record: Arc<dyn ShortOfDisk>,
        steps: Arc<dyn StepDisk>,
        stopped: Arc<StoppedSteps>,
    ) -> Self {
        Self {
            reserve,
            node,
            record,
            steps,
            stopped,
            short: false,
            recorded: None,
            fall: Fall::default(),
        }
    }

    /// Look for as long as this process runs.
    pub async fn run(mut self) {
        let mut every = tokio::time::interval(LOOKS_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            self.look().await;
        }
    }

    /// Look at the disk once and do what its figures ask for.
    pub async fn look(&mut self) {
        let available = self.reserve.available();
        let short = available.is_some_and(|free| {
            self.reserve.is_used(free) || (self.short && !self.reserve.is_free_again(free))
        });
        if short && !self.short {
            tracing::error!(
                node = %self.node,
                available_bytes = available,
                "This server's disk reserve is used: it takes no new workflow step until more is free"
            );
        } else if self.short && !short {
            tracing::info!(
                node = %self.node,
                available_bytes = available,
                "This server takes workflow steps again: its disk reserve is free, or its disk cannot be read"
            );
        }
        self.short = short;
        metrics::gauge!("aegis_step_disk_short").set(if short { 1.0 } else { 0.0 });

        // First, and without the record: it may stand on this same disk.
        self.stop_when_it_falls(available).await;

        if self.recorded != Some(short) {
            let told = tokio::time::timeout(
                RECORD_ANSWERS_WITHIN,
                self.record.short_of_disk(self.node, short),
            );
            let failed = match told.await {
                Ok(Ok(())) => {
                    self.recorded = Some(short);
                    return;
                }
                Ok(Err(e)) => e.to_string(),
                Err(_) => "no answer in time".to_string(),
            };
            tracing::warn!(error = %failed, short, "whether this server is short of disk space was not recorded; it is tried again");
        }
    }

    async fn stop_when_it_falls(&mut self, available: Option<u64>) {
        if self.fall.goes_on(&self.reserve, available) {
            self.stop_the_largest().await;
        }
    }

    async fn stop_the_largest(&self) {
        let listed = tokio::time::timeout(ENGINE_ANSWERS_WITHIN, self.steps.running())
            .await
            .unwrap_or_else(|_| Err("no answer in time".to_string()));
        let mut running = match listed {
            Ok(running) => running,
            Err(e) => {
                tracing::error!(error = %e, "the disk is filling, and the engine did not say what each step holds; no step was stopped");
                return;
            }
        };
        // The answer takes a while, and a step may have ended meanwhile.
        if !self.reserve.is_used_now() {
            return;
        }
        let largest = running
            .iter()
            .filter(|container| container.holds >= HOLDS_AT_LEAST)
            .max_by_key(|container| container.holds)
            .cloned();
        let Some(largest) = largest else {
            tracing::error!(
                "the disk is filling, and no workflow step holds much of it; no step was stopped"
            );
            return;
        };
        // A step cannot go on without its service. It ends first, so that it
        // is told why and does not fail on the missing service.
        running.retain(|container| {
            container.id == largest.id
                || (largest.service
                    && !container.service
                    && container.run == largest.run
                    && container.state == largest.state)
        });
        running.sort_by_key(|container| container.service);
        for container in &running {
            // Said before the stop: the step's end is read at once.
            self.stopped.say(
                &container.id,
                stopped_sentence(largest.service, largest.holds),
            );
            match self.steps.stop(&container.id).await {
                Ok(()) => tracing::warn!(
                    container_id = %container.id,
                    execution_id = %container.run,
                    state = %container.state,
                    holds_bytes = container.holds,
                    "a workflow step was stopped: the disk was filling, and of the steps it held the most"
                ),
                Err(e) => {
                    self.stopped.forget(&container.id);
                    tracing::warn!(container_id = %container.id, error = %e, "a workflow step was not stopped");
                }
            }
        }
    }
}
