// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether this node still runs container steps, as metrics (zaru
//! ITEM-1978). A node that refuses every step answers every health check, and
//! each refusal goes to the run that asked: without these counters nothing
//! tells an operator.

use crate::application::run_container_step::{RunContainerStepError, RunContainerStepOutput};
use crate::domain::network_layer::RunNetworkError;
use crate::domain::runtime::ContainerStepError;

/// Every try of a container step, by whether its container ran.
pub const STEP_TRIES_METRIC: &str = "aegis_container_step_tries_total";
/// Every container this node could not place on its run's network, by cause.
/// A network the step's policy or context does not allow is not one of them.
pub const RUN_NETWORK_FAILURES_METRIC: &str = "aegis_run_network_failures_total";

const RAN: &str = "ran";
const NOT_RUN: &str = "not_run";
const CAUSES: [&str; 8] = [
    "not_built",
    "engine_too_old",
    "podman_api_needed",
    "engine_version_unread",
    "pool_spent",
    "no_address_free",
    "run_ended",
    "runtime",
];

/// Report every counter at 0 from the start: a counter that is born at 1
/// shows an alert rule no increase.
pub fn register_container_step_metrics() {
    for outcome in [RAN, NOT_RUN] {
        metrics::counter!(STEP_TRIES_METRIC, "outcome" => outcome).absolute(0);
    }
    for cause in CAUSES {
        metrics::counter!(RUN_NETWORK_FAILURES_METRIC, "cause" => cause).absolute(0);
    }
}

fn count(metric: &'static str, label: &'static str, value: &'static str) {
    metrics::counter!(metric, label => value).increment(1);
}

/// One try of a container step, counted when it is dropped: not run, unless
/// [`Self::ended`] said otherwise.
pub(crate) struct StepTry {
    ran: bool,
}

impl StepTry {
    pub(crate) fn begin() -> Self {
        Self { ran: false }
    }

    /// The try ended with `result`. A container stopped at its time limit or
    /// at a resource limit ran, as one that exited did, its files stored or
    /// not.
    pub(crate) fn ended(&mut self, result: &Result<RunContainerStepOutput, RunContainerStepError>) {
        self.ran = matches!(
            result,
            Ok(_)
                | Err(RunContainerStepError::NotStored(_))
                | Err(RunContainerStepError::FilesMayBeMissing(_))
                | Err(RunContainerStepError::Step(
                    ContainerStepError::TimeoutExpired { .. }
                        | ContainerStepError::ResourceExhausted { .. }
                ))
        );
    }
}

impl Drop for StepTry {
    fn drop(&mut self) {
        let outcome = if self.ran { RAN } else { NOT_RUN };
        count(STEP_TRIES_METRIC, "outcome", outcome);
    }
}

/// A container of `run` was not placed on its run's network.
pub(crate) fn run_network_failed(run: uuid::Uuid, error: &RunNetworkError) {
    let cause = match error {
        RunNetworkError::NotBuilt => "not_built",
        RunNetworkError::EngineTooOld { .. } => "engine_too_old",
        RunNetworkError::PodmanApiNeeded => "podman_api_needed",
        RunNetworkError::EngineVersionUnread { .. } => "engine_version_unread",
        RunNetworkError::PoolSpent => "pool_spent",
        RunNetworkError::NoAddressFree { .. } => "no_address_free",
        RunNetworkError::RunEnded(_) => "run_ended",
        RunNetworkError::Runtime(_) => "runtime",
        // Told to its run alone, as a context's refusal is.
        RunNetworkError::Refused(_) => return,
    };
    count(RUN_NETWORK_FAILURES_METRIC, "cause", cause);
    tracing::error!(%run, cause, %error, "a container was not placed on its run's network");
}

#[cfg(test)]
mod tests {
    use super::*;
    use metrics_exporter_prometheus::PrometheusBuilder;

    fn scrape_of(work: impl FnOnce()) -> String {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, work);
        handle.render()
    }

    #[test]
    fn every_counter_is_reported_at_0_before_the_first_step() {
        let scrape = scrape_of(register_container_step_metrics);
        for outcome in [RAN, NOT_RUN] {
            let line = format!("{STEP_TRIES_METRIC}{{outcome=\"{outcome}\"}} 0");
            assert!(scrape.contains(&line), "{line} is not in {scrape}");
        }
        for cause in CAUSES {
            let line = format!("{RUN_NETWORK_FAILURES_METRIC}{{cause=\"{cause}\"}} 0");
            assert!(scrape.contains(&line), "{line} is not in {scrape}");
        }
    }

    #[test]
    fn a_step_stopped_at_its_time_limit_ran_and_one_without_its_image_did_not() {
        let scrape = scrape_of(|| {
            StepTry::begin().ended(&Err(RunContainerStepError::Step(
                ContainerStepError::TimeoutExpired { timeout_secs: 1 },
            )));
            StepTry::begin().ended(&Err(RunContainerStepError::Step(
                ContainerStepError::ImagePullFailed {
                    image: "rust".to_string(),
                    error: "403".to_string(),
                },
            )));
        });
        for outcome in [RAN, NOT_RUN] {
            let line = format!("{STEP_TRIES_METRIC}{{outcome=\"{outcome}\"}} 1");
            assert!(scrape.contains(&line), "{line} is not in {scrape}");
        }
    }
}
