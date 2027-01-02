// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run that fails, reaches its time limit or is ended from outside leaves
//! none of the runs it started at work, as a cancelled one leaves none: each
//! reads "cancelled" and its container is ended. A run that completed is left
//! out, and so are the runs below another run.

use super::*;
use crate::application::cluster::execution_adoption::tests::{beside_a_dead_node, held};
use crate::application::runs_below_failed::RunsBelowFailed;
use crate::domain::cluster::NodeId;
use crate::domain::cluster_membership::{DutyFence, ExecutionAdoptionRepository, NodeProcess};

/// `agent`, with `seconds` as the time limit of a whole run.
fn limited(mut agent: Agent, seconds: u64) -> Agent {
    let security = serde_json::json!({ "resources": { "timeout": format!("{seconds}s") } });
    agent.manifest.spec.security =
        Some(serde_json::from_value(security).expect("a security section"));
    agent
}

impl Node {
    /// Hears the ends this node tells, as the daemon does.
    fn hearing_ends(&self) -> tokio::task::JoinHandle<()> {
        let below = RunsBelowFailed::new(self.service.clone(), self.records.clone());
        Arc::new(below).listen(&self.bus)
    }

    /// Waits until the container of `id` is ended.
    async fn container_is_ended(&self, id: ExecutionId) {
        timeout(SOON, async {
            while !self.container_ended(id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the container is ended");
    }
}

/// The judge of a run that reaches its time limit is cancelled.
#[tokio::test]
async fn a_run_that_reaches_its_time_limit_leaves_no_judge_at_work() {
    let mut worker = limited(make_agent("worker", None, None), 2);
    worker.manifest.spec.execution = Some(ExecutionStrategy {
        validation: Some(vec![ValidatorSpec::Semantic {
            judge_agent: "output-judge".to_string(),
            criteria: "the output answers the task".to_string(),
            min_score: 0.7,
            min_confidence: 0.0,
            timeout_seconds: 60,
        }]),
        ..Default::default()
    });
    let judge = make_agent("output-judge", Some("judge"), None);
    let node = node(&[&worker, &judge], &[&judge]).await;
    let hearing = node.hearing_ends();
    let mut receiver = node.bus.subscribe();

    let run = node.start(&worker).await;
    let judging = node.at_work_below(run).await;

    assert_eq!(node.ended(run).await, ExecutionStatus::Failed);
    assert_eq!(node.ended(judging).await, ExecutionStatus::Cancelled);
    let told = ends_told(&mut receiver).await;
    assert_eq!(
        told,
        HashMap::from([(run, vec!["timed out"]), (judging, vec!["cancelled"])])
    );
    assert!(
        node.container_ended(judging),
        "the judge's container goes on"
    );
    hearing.abort();
}

/// A run that is ended as failed from outside its supervisor, here as the
/// container reaper ends one past its bound, leaves no run below it at work,
/// at whatever depth. The runs below another run go on.
#[tokio::test]
async fn a_run_ended_as_failed_from_outside_leaves_no_run_below_it_at_work() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let hearing = node.hearing_ends();
    let run = node.on_record(ExecutionStatus::Running).await;
    let other = node.on_record(ExecutionStatus::Running).await;
    let child = node.start_below(run, &slow).await.unwrap();
    let childs_child = node.start_below(child, &slow).await.unwrap();
    let others_child = node.start_below(other, &slow).await.unwrap();
    for parent in [run, child, other] {
        node.at_work_below(parent).await;
    }

    let mut outlived = node
        .records
        .find_by_id_unscoped(run)
        .await
        .unwrap()
        .unwrap();
    outlived.timeout_seconds = Some(1);
    let later = Utc::now() + chrono::Duration::days(1);
    let ended = fail_execution_outlived_bound(node.records.as_ref(), &node.bus, outlived, later)
        .await
        .unwrap();
    assert!(ended, "the run outlived its bound");

    for id in [child, childs_child] {
        assert_eq!(node.ended(id).await, ExecutionStatus::Cancelled);
        node.container_is_ended(id).await;
    }
    assert_eq!(node.status(run).await, ExecutionStatus::Failed);
    assert_eq!(node.status(others_child).await, ExecutionStatus::Running);
    assert!(!node.container_ended(others_child));
    hearing.abort();
}

/// The dead node owned `run` alone; its end is written to `records`.
struct OwnedByTheDead {
    records: Arc<Records>,
    run: ExecutionId,
}

#[async_trait]
impl ExecutionAdoptionRepository for OwnedByTheDead {
    async fn unfinished_of(&self, _: NodeId) -> anyhow::Result<Vec<(Execution, bool)>> {
        let run = self.records.find_by_id_unscoped(self.run).await?;
        Ok(run.into_iter().map(|run| (run, false)).collect())
    }

    async fn adopt(
        &self,
        ended: &Execution,
        _: NodeId,
        _: NodeProcess,
        _: DutyFence,
    ) -> anyhow::Result<bool> {
        Ok(self.records.end_for_tenant(&ended.tenant_id, ended).await?)
    }
}

/// A run adopted as failed from a dead node leaves no run below it at work on
/// a live one, at whatever depth. The runs below another run go on.
#[tokio::test]
async fn a_run_adopted_as_failed_leaves_no_run_below_it_at_work() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let hearing = node.hearing_ends();
    let run = node.on_record(ExecutionStatus::Running).await;
    let other = node.on_record(ExecutionStatus::Running).await;
    let child = node.start_below(run, &slow).await.unwrap();
    let childs_child = node.start_below(child, &slow).await.unwrap();
    let others_child = node.start_below(other, &slow).await.unwrap();
    for parent in [run, child, other] {
        node.at_work_below(parent).await;
    }
    let owned = Arc::new(OwnedByTheDead {
        records: node.records.clone(),
        run,
    });
    let adoption = beside_a_dead_node(owned, node.bus.clone()).await;

    assert_eq!(adoption.run_once(held()).await, 1);

    for id in [child, childs_child] {
        assert_eq!(node.ended(id).await, ExecutionStatus::Cancelled);
        node.container_is_ended(id).await;
    }
    assert_eq!(node.status(run).await, ExecutionStatus::Failed);
    assert_eq!(node.status(others_child).await, ExecutionStatus::Running);
    assert!(!node.container_ended(others_child));
    hearing.abort();
}

/// A run that completed is left out: what is below it goes on.
#[tokio::test]
async fn a_run_that_completed_leaves_the_runs_below_it_as_they_are() {
    let slow = make_agent("slow", None, None);
    let quick = make_agent("quick", None, None);
    let node = node(&[&slow, &quick], &[&slow]).await;
    let hearing = node.hearing_ends();
    let run = node.on_record(ExecutionStatus::Running).await;

    let finished = node.start_below(run, &quick).await.unwrap();
    node.completed(finished).await;
    let below = node.start_below(finished, &slow).await.unwrap();
    node.at_work_below(finished).await;
    tokio::time::sleep(QUIET).await;

    assert_eq!(node.status(below).await, ExecutionStatus::Running);
    assert!(!node.container_ended(below));
    hearing.abort();
}

/// An output handler that reaches its own time limit cancels the agent it
/// started. The handler is not required, so the run completes.
#[tokio::test]
async fn an_output_handler_that_reaches_its_time_limit_leaves_no_agent_at_work() {
    let mut worker = make_agent("worker", None, None);
    worker.manifest.spec.output_handler = Some(OutputHandlerConfig::Agent {
        agent_id: "reporter".to_string(),
        input_template: None,
        timeout_seconds: Some(1),
        required: false,
    });
    let reporter = make_agent("reporter", None, None);
    let node = node(&[&worker, &reporter], &[&reporter]).await;

    let run = node.start(&worker).await;
    let reporting = node.at_work_below(run).await;

    assert_eq!(node.ended(reporting).await, ExecutionStatus::Cancelled);
    assert_eq!(node.ended(run).await, ExecutionStatus::Completed);
    node.container_is_ended(reporting).await;
}

/// Nothing more is started below a failed run.
#[tokio::test]
async fn a_failed_run_starts_no_run_below_it() {
    let agent = make_agent("worker", None, None);
    let node = node(&[&agent], &[]).await;
    let run = node.on_record(ExecutionStatus::Failed).await;

    let refused = node
        .start_below(run, &agent)
        .await
        .expect_err("the start is refused");

    assert!(refused.to_string().contains("has failed"), "{refused}");
    let recorded = node
        .records
        .find_recent_for_tenant(&node.tenant, 10, 0)
        .await
        .unwrap();
    assert_eq!(recorded.len(), 1, "only the failed run is on record");
}

/// Nothing starts in a workflow run that has failed, below an agent of it or
/// on its own.
#[tokio::test]
async fn nothing_starts_in_a_failed_workflow_run() {
    let agent = make_agent("worker", None, None);
    let node = node(&[&agent], &[]).await;
    let failed = node.workflow_run(ExecutionStatus::Failed).await;
    let step = node
        .on_record_in(Some(failed), ExecutionStatus::Completed)
        .await;

    let below = node
        .service
        .start_child_execution(agent.id, node.work_in(Some(failed)), step)
        .await
        .unwrap();
    assert_eq!(node.ended(below).await, ExecutionStatus::Cancelled);

    let context = "test-ctx".to_string();
    let refused = node
        .service
        .start_execution(agent.id, node.work_in(Some(failed)), context, None)
        .await
        .expect_err("the start is refused");
    assert!(refused.to_string().contains("has failed"), "{refused}");
    assert!(node.containers.at_work.lock().unwrap().is_empty());
}

/// The agents of a workflow run that failed are cancelled, as those of a
/// cancelled one are; another run's go on.
#[tokio::test]
async fn a_failed_workflow_runs_agents_are_cancelled() {
    let node = node(&[], &[]).await;
    let failed = node.workflow_run(ExecutionStatus::Failed).await;
    let other = node.workflow_run(ExecutionStatus::Running).await;
    let agent = node
        .on_record_in(Some(failed), ExecutionStatus::Running)
        .await;
    let finished = node
        .on_record_in(Some(failed), ExecutionStatus::Completed)
        .await;
    let others = node
        .on_record_in(Some(other), ExecutionStatus::Running)
        .await;
    let agents = Arc::new(CancelledRunAgents::new(
        node.service.clone(),
        node.records.clone(),
        node.workflow_runs.clone(),
    ));
    let listening = agents.listen(&node.bus);

    node.bus
        .publish_workflow_event(WorkflowEvent::WorkflowExecutionFailed {
            execution_id: failed,
            reason: "a state failed".to_string(),
            failed_at: Utc::now(),
        });

    assert_eq!(node.ended(agent).await, ExecutionStatus::Cancelled);
    assert_eq!(node.status(finished).await, ExecutionStatus::Completed);
    assert_eq!(node.status(others).await, ExecutionStatus::Running);
    listening.abort();
}

/// A run an earlier process left, on which a cancel is recorded, is ended as
/// cancelled by the restart pass, and so is the run below it; another run
/// reads failed as before. Each has one end.
#[tokio::test]
async fn the_restart_pass_ends_a_run_with_a_recorded_cancel_and_what_is_below_it_as_cancelled() {
    let node = node(&[], &[]).await;
    let run = node.on_record(ExecutionStatus::Running).await;
    let other = node.on_record(ExecutionStatus::Running).await;
    let parent = node
        .records
        .find_by_id_unscoped(run)
        .await
        .unwrap()
        .unwrap();
    let mut child = Execution::new_child(AgentId::new(), parent.input.clone(), 1, &parent).unwrap();
    child.tenant_id = node.tenant.clone();
    child.start();
    node.records
        .save_for_tenant(&node.tenant, &child)
        .await
        .unwrap();
    node.records.cancel_recorded.lock().unwrap().push(run);
    let mut receiver = node.bus.subscribe();

    let ended = fail_executions_cut_by_restart(node.records.as_ref(), &node.bus)
        .await
        .unwrap();

    assert_eq!(ended.len(), 3, "{ended:?}");
    for id in [run, child.id] {
        assert_eq!(node.status(id).await, ExecutionStatus::Cancelled);
    }
    assert_eq!(node.status(other).await, ExecutionStatus::Failed);
    let told = ends_told(&mut receiver).await;
    assert_eq!(
        told,
        HashMap::from([
            (run, vec!["cancelled"]),
            (child.id, vec!["cancelled"]),
            (other, vec!["failed"]),
        ])
    );
}

/// What the restart pass ended is handed on: a run below one of them that
/// another process still runs is cancelled.
#[tokio::test]
async fn the_runs_below_what_the_restart_pass_ended_are_cancelled() {
    let slow = make_agent("slow", None, None);
    let node = node(&[&slow], &[&slow]).await;
    let run = node.on_record(ExecutionStatus::Failed).await;
    let untouched = node.on_record(ExecutionStatus::Running).await;
    let mut below = node.records.find_by_id_unscoped(untouched).await.unwrap();
    let below = below.as_mut().unwrap();
    below.id = ExecutionId::new();
    below.hierarchy.parent_execution_id = Some(run);
    node.records
        .save_for_tenant(&node.tenant, below)
        .await
        .unwrap();
    let ends = RunsBelowFailed::new(node.service.clone(), node.records.clone());

    ends.cancel_below_each(vec![run]).await;

    assert_eq!(node.status(below.id).await, ExecutionStatus::Cancelled);
    assert_eq!(node.status(run).await, ExecutionStatus::Failed);
    assert_eq!(node.status(untouched).await, ExecutionStatus::Running);
}
