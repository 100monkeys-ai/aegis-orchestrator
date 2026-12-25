// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's record that cannot be read is never read as "no run"
//! (aegis-architecture ITEM-316, storage.rs). The profile and the workload
//! a run's gated step is held to are refused with the sentence. A run's
//! agent call is asked of its person, with no standing choice applied.

use super::approval_gate_tests::{harness, RUN_PROFILE, UNREADABLE_EXECUTION};
use crate::domain::execution::ExecutionId;
use crate::domain::workflow::StepApproval;

#[tokio::test]
async fn a_runs_profile_that_cannot_be_read_is_refused_not_none() {
    let h = harness().await;
    let profile = h
        .service
        .profile_of_run(&h.tenant, UNREADABLE_EXECUTION)
        .await;
    assert!(
        format!("{profile:?}").contains("could not be read"),
        "a run's profile whose record could not be read was answered: {profile:?}"
    );
    let recorded = h
        .service
        .profile_of_run(&h.tenant, h.profiled_execution)
        .await;
    assert!(
        format!("{recorded:?}").contains(RUN_PROFILE),
        "a recorded run's profile was not answered: {recorded:?}"
    );
}

#[tokio::test]
async fn a_runs_workload_that_cannot_be_read_is_refused_not_none() {
    let h = harness().await;
    let workload = h
        .service
        .workload_of_run(&h.tenant, UNREADABLE_EXECUTION)
        .await;
    assert!(
        format!("{workload:?}").contains("could not be read"),
        "a run's workload whose record could not be read was answered: {workload:?}"
    );
}

#[tokio::test]
async fn an_agent_call_whose_run_cannot_be_read_is_asked_of_its_person() {
    let h = harness().await;
    let unreadable = h
        .service
        .run_approval_of_agent_call(&h.tenant, UNREADABLE_EXECUTION, "aegis.task.execute")
        .await;
    assert!(
        matches!(&unreadable, Some(run) if run.approval == StepApproval::Ask),
        "an agent call whose run record could not be read was left to a standing choice: {unreadable:?}"
    );
    let none = h
        .service
        .run_approval_of_agent_call(&h.tenant, ExecutionId::new(), "aegis.task.execute")
        .await;
    assert_eq!(
        none, None,
        "a call with no run record took a run's approval"
    );
}
