// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a step's container uses while it runs (zaru ITEM-2019).
//!
//! The engine answers a container's figures only while it runs, and they are
//! gone with it, so they are read again and again until the step ends. A
//! figure is therefore the highest one *seen*: a peak between two readings is
//! missed. Podman 4.9 on cgroup v2 answers anonymous memory alone, neither
//! file cache nor what the step wrote to a tmpfs; Docker counts the file cache
//! in and says how much of it is idle, which is taken off here.

use crate::domain::runtime::StepUse;
use bollard::models::ContainerStatsResponse;
use bollard::query_parameters::{InspectContainerOptions, StatsOptionsBuilder};
use bollard::Docker;
use futures::StreamExt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::task::JoinHandle;
use tokio::time::{interval, timeout, Duration, MissedTickBehavior};
use tracing::debug;

/// How often a running step's use is read.
const READ_EVERY: Duration = Duration::from_secs(2);

/// How long the engine is given for one answer.
const ANSWER_BUDGET: Duration = Duration::from_secs(10);

/// Reads what one container uses, from [`StepMeter::start`] to
/// [`StepMeter::end`] or until it is dropped. It never fails a step.
pub(crate) struct StepMeter {
    docker: Docker,
    container_id: String,
    seen: Arc<Mutex<StepUse>>,
    reader: JoinHandle<()>,
}

impl StepMeter {
    pub(crate) fn start(docker: &Docker, container_id: &str) -> Self {
        Self::reading_every(READ_EVERY, docker, container_id)
    }

    fn reading_every(period: Duration, docker: &Docker, container_id: &str) -> Self {
        let seen = Arc::new(Mutex::new(StepUse::default()));
        let reader = tokio::spawn(read_on(
            period,
            docker.clone(),
            container_id.to_string(),
            seen.clone(),
        ));
        Self {
            docker: docker.clone(),
            container_id: container_id.to_string(),
            seen,
            reader,
        }
    }

    /// What was seen, and whether the engine says that something in the
    /// container was killed for memory. Called once the step has ended and
    /// before its container is removed.
    pub(crate) async fn end(self) -> StepUse {
        self.reader.abort();
        let mut used = *locked(&self.seen);
        used.memory_killed = killed_for_memory(&self.docker, &self.container_id).await;
        used
    }
}

impl Drop for StepMeter {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

fn locked(seen: &Mutex<StepUse>) -> MutexGuard<'_, StepUse> {
    seen.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn read_on(
    period: Duration,
    docker: Docker,
    container_id: String,
    seen: Arc<Mutex<StepUse>>,
) {
    let mut every = interval(period);
    every.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let options = StatsOptionsBuilder::default()
            .stream(false)
            .one_shot(true)
            .build();
        let mut answers = Box::pin(docker.stats(&container_id, Some(options)));
        match timeout(ANSWER_BUDGET, answers.next()).await {
            Ok(Some(Ok(stats))) => locked(&seen).take(held_memory(&stats), cpu_ms(&stats)),
            Ok(Some(Err(e))) => {
                debug!(container_id = %container_id, error = %e, "a step's use was not read");
            }
            Ok(None) | Err(_) => {
                debug!(container_id = %container_id, "the engine did not answer a step's use");
            }
        }
    }
}

/// The memory a container holds, without file cache the kernel can take back.
fn held_memory(stats: &ContainerStatsResponse) -> Option<u64> {
    let memory = stats.memory_stats.as_ref()?;
    let idle_cache = memory
        .stats
        .as_ref()
        .and_then(|lines| lines.get("inactive_file"))
        .copied()
        .unwrap_or(0);
    Some(memory.usage?.saturating_sub(idle_cache))
}

/// The CPU time a container has used since it started.
fn cpu_ms(stats: &ContainerStatsResponse) -> Option<u64> {
    let nanoseconds = stats.cpu_stats.as_ref()?.cpu_usage.as_ref()?.total_usage?;
    Some(nanoseconds / 1_000_000)
}

/// The engine's word on whether something in the container was killed for
/// memory; `None` when it did not answer. It can be true for a step that
/// exited 0: a child was killed and the step went on.
async fn killed_for_memory(docker: &Docker, container_id: &str) -> Option<bool> {
    let asked = docker.inspect_container(container_id, None::<InspectContainerOptions>);
    match timeout(ANSWER_BUDGET, asked).await {
        Ok(Ok(inspected)) => inspected.state?.oom_killed,
        Ok(Err(e)) => {
            debug!(container_id = %container_id, error = %e, "an ended step was not inspected");
            None
        }
        Err(_) => {
            debug!(container_id = %container_id, "the engine did not answer for an ended step");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::StepMeter;
    use crate::domain::runtime::StepUse;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    const MIB: u64 = 1 << 20;

    /// What a step is seen to use on an engine that answers `readings` in
    /// turn, the last one from then on, and inspects the ended step as `state`.
    async fn metered(readings: &[&str], state: &str) -> StepUse {
        let socket =
            std::env::temp_dir().join(format!("aegis-step-meter-{}.sock", uuid::Uuid::new_v4()));
        let readings: Arc<Vec<String>> =
            Arc::new(readings.iter().map(|text| text.to_string()).collect());
        let answered = Arc::new(AtomicUsize::new(0));
        let inspected = format!(r#"{{"State":{state}}}"#);
        let app = {
            let (readings, answered) = (readings.clone(), answered.clone());
            axum::Router::new().fallback(move |uri: axum::http::Uri| {
                let body = if uri.path().ends_with("/stats") {
                    let turn = answered.fetch_add(1, Ordering::SeqCst);
                    readings[turn.min(readings.len() - 1)].clone()
                } else {
                    inspected.clone()
                };
                async move { body }
            })
        };
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind the engine socket");
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker = bollard::Docker::connect_with_unix(
            socket.to_str().expect("a UTF-8 socket path"),
            10,
            bollard::API_DEFAULT_VERSION,
        )
        .expect("a client on the engine socket");

        let meter = StepMeter::reading_every(Duration::from_millis(5), &docker, "a-step");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        // One more than there are: the last of them has then been taken in.
        while answered.load(Ordering::SeqCst) <= readings.len()
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let used = meter.end().await;
        let _ = std::fs::remove_file(&socket);
        used
    }

    /// Podman's answer: anonymous memory, no lines of its own, no maximum.
    fn podman(mib: u64, cpu_ms: u64) -> String {
        format!(
            r#"{{"cpu_stats":{{"cpu_usage":{{"total_usage":{}}}}},"memory_stats":{{"usage":{},"max_usage":0}}}}"#,
            cpu_ms * 1_000_000,
            mib * MIB
        )
    }

    /// The figures go with the container, so the highest of what was seen is
    /// kept, and the CPU time of the last reading (zaru ITEM-2019).
    #[tokio::test]
    async fn a_step_keeps_the_most_memory_seen_and_its_cpu_time() {
        let readings = [podman(100, 10), podman(700, 900), podman(300, 1500)];
        let readings: Vec<&str> = readings.iter().map(String::as_str).collect();
        let used = metered(&readings, r#"{"OOMKilled":false}"#).await;
        assert_eq!(used.memory_highest_bytes, Some(700 * MIB));
        assert_eq!(used.cpu_ms, Some(1500));
        assert_eq!(used.memory_killed, Some(false));
        assert!(used.readings >= 3, "{used:?}");
    }

    /// Podman answers zeros, or nothing, for a container that has ended: that
    /// is no reading, and never a step that used 0 bytes.
    #[tokio::test]
    async fn an_empty_answer_is_no_reading() {
        for ended in [podman(0, 0), String::new(), "{}".to_string()] {
            let used = metered(&[&ended], r#"{"OOMKilled":true}"#).await;
            assert_eq!(used.memory_highest_bytes, None, "{ended:?}");
            assert_eq!(used.cpu_ms, None, "{ended:?}");
            assert_eq!(used.readings, 0, "{ended:?}");
            assert_eq!(used.memory_killed, Some(true), "{ended:?}");
        }
    }

    /// Docker counts file cache in; what of it is idle is not the step's need.
    #[tokio::test]
    async fn idle_file_cache_is_not_counted() {
        let docker = format!(
            r#"{{"memory_stats":{{"usage":{},"stats":{{"inactive_file":{}}}}}}}"#,
            900 * MIB,
            650 * MIB
        );
        let used = metered(&[&docker], "{}").await;
        assert_eq!(used.memory_highest_bytes, Some(250 * MIB));
        assert_eq!(used.memory_killed, None);
    }
}
