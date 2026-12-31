// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Fleet Operations Domain (ADR-117 §D)
//!
//! Multi-target dispatch primitives for Edge Mode.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

use crate::domain::edge::EdgeTarget;
use crate::domain::shared_kernel::NodeId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FleetCommandId(pub Uuid);

impl FleetCommandId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for FleetCommandId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for FleetCommandId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FleetMode {
    Sequential,
    Parallel,
    Rolling { batch: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailurePolicy {
    FailFast,
    ContinueOnError,
    StopAfter(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetDispatchPolicy {
    pub mode: FleetMode,
    pub max_concurrency: Option<usize>,
    pub failure_policy: FailurePolicy,
    pub require_min_targets: Option<usize>,
    #[serde(with = "humantime_serde")]
    pub per_target_deadline: Duration,
}

impl Default for FleetDispatchPolicy {
    fn default() -> Self {
        Self {
            mode: FleetMode::Sequential,
            max_concurrency: None,
            failure_policy: FailurePolicy::FailFast,
            require_min_targets: None,
            per_target_deadline: Duration::from_secs(60),
        }
    }
}

/// A fleet call's dispatch choices as a caller names them, the same over
/// REST and through `aegis.edge.fleet.invoke`: `mode` is `sequential`
/// (default), `parallel` or `rolling` (with `batch`); `failure_policy` is
/// `fail-fast` (default), `continue` or `stop-after` (with `stop_after`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FleetPolicyChoice {
    pub mode: Option<String>,
    pub batch: Option<usize>,
    pub max_concurrency: Option<usize>,
    pub failure_policy: Option<String>,
    pub stop_after: Option<usize>,
    pub require_min_targets: Option<usize>,
    pub deadline_secs: Option<u64>,
}

/// The longest deadline a fleet call may choose for each host: a day. That
/// leaves room for a build step that runs for tens of minutes, and both sides
/// can keep it (DEC-117 clause 9).
pub const MAX_FLEET_DEADLINE_SECS: u64 = 86_400;

impl FleetDispatchPolicy {
    /// The policy `choice` names; what it leaves out is the default. A
    /// `deadline_secs` above [`MAX_FLEET_DEADLINE_SECS`] is refused, with the
    /// sentence the caller is answered.
    pub fn from_choice(choice: &FleetPolicyChoice) -> Result<Self, String> {
        if let Some(secs) = choice.deadline_secs {
            if secs > MAX_FLEET_DEADLINE_SECS {
                return Err(format!(
                    "deadline_secs {secs} is above the longest fleet deadline, {MAX_FLEET_DEADLINE_SECS} seconds"
                ));
            }
        }
        let default = Self::default();
        Ok(Self {
            mode: match choice.mode.as_deref() {
                Some("parallel") => FleetMode::Parallel,
                Some("rolling") => FleetMode::Rolling {
                    batch: choice.batch.unwrap_or(1).max(1),
                },
                _ => default.mode,
            },
            max_concurrency: choice.max_concurrency,
            failure_policy: match choice.failure_policy.as_deref() {
                Some("continue") => FailurePolicy::ContinueOnError,
                Some("stop-after") => FailurePolicy::StopAfter(choice.stop_after.unwrap_or(1)),
                _ => default.failure_policy,
            },
            require_min_targets: choice.require_min_targets,
            per_target_deadline: choice
                .deadline_secs
                .map(Duration::from_secs)
                .unwrap_or(default.per_target_deadline),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkipReason {
    Disconnected,
    RevokedDuringDispatch,
    CrossTenant,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetSummary {
    pub ok: usize,
    pub err: usize,
    pub timed_out: usize,
    pub skipped: usize,
}

/// In-memory descriptor of a running fleet operation. Persistence is not
/// required — fleet bookkeeping is transient per ADR-117.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetCommand {
    pub fleet_command_id: FleetCommandId,
    pub target: EdgeTarget,
    pub tool_name: String,
    pub policy: FleetDispatchPolicy,
    pub started_at: DateTime<Utc>,
    pub targets_resolved: Vec<NodeId>,
    pub targets_skipped: Vec<(NodeId, SkipReason)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerNodeOutcome {
    pub node_id: NodeId,
    pub ok: bool,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
    pub exit_code: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FleetExecutionResult {
    pub fleet_command_id: FleetCommandId,
    pub targets_resolved: Vec<NodeId>,
    pub targets_skipped: Vec<(NodeId, SkipReason)>,
    pub per_node: Vec<PerNodeOutcome>,
    pub summary: FleetSummary,
    pub cancelled: bool,
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_fleet_policy_is_read_from_its_choices() {
        let choice: FleetPolicyChoice = serde_json::from_value(serde_json::json!({
            "mode": "rolling", "batch": 3, "max_concurrency": 2,
            "failure_policy": "stop-after", "stop_after": 4,
            "require_min_targets": 5, "deadline_secs": 9,
        }))
        .unwrap();
        let policy = FleetDispatchPolicy::from_choice(&choice).unwrap();
        assert_eq!(policy.mode, FleetMode::Rolling { batch: 3 });
        assert_eq!(policy.max_concurrency, Some(2));
        assert_eq!(policy.failure_policy, FailurePolicy::StopAfter(4));
        assert_eq!(policy.require_min_targets, Some(5));
        assert_eq!(policy.per_target_deadline, Duration::from_secs(9));

        let parallel = FleetDispatchPolicy::from_choice(&FleetPolicyChoice {
            mode: Some("parallel".into()),
            failure_policy: Some("continue".into()),
            ..FleetPolicyChoice::default()
        })
        .unwrap();
        assert_eq!(parallel.mode, FleetMode::Parallel);
        assert_eq!(parallel.failure_policy, FailurePolicy::ContinueOnError);

        let unchosen = FleetDispatchPolicy::from_choice(&FleetPolicyChoice::default()).unwrap();
        let default = FleetDispatchPolicy::default();
        assert_eq!(unchosen.mode, default.mode);
        assert_eq!(unchosen.failure_policy, default.failure_policy);
        assert_eq!(unchosen.per_target_deadline, default.per_target_deadline);
    }

    use super::*;

    /// A chosen deadline is one both sides can keep (DEC-117 clause 9): up
    /// to `MAX_FLEET_DEADLINE_SECS` is taken, a longer one is refused.
    #[test]
    fn a_fleet_deadline_above_the_longest_is_refused() {
        let choosing = |secs: u64| FleetPolicyChoice {
            deadline_secs: Some(secs),
            ..FleetPolicyChoice::default()
        };
        let longest = FleetDispatchPolicy::from_choice(&choosing(MAX_FLEET_DEADLINE_SECS)).unwrap();
        assert_eq!(
            longest.per_target_deadline,
            Duration::from_secs(MAX_FLEET_DEADLINE_SECS)
        );
        assert!(i64::try_from(MAX_FLEET_DEADLINE_SECS).is_ok());
        for secs in [MAX_FLEET_DEADLINE_SECS + 1, i64::MAX as u64 + 1, u64::MAX] {
            let refused = FleetDispatchPolicy::from_choice(&choosing(secs)).unwrap_err();
            assert!(refused.contains("deadline_secs"), "{refused}");
        }
    }

    #[test]
    fn default_policy_is_conservative() {
        let p = FleetDispatchPolicy::default();
        assert!(matches!(p.mode, FleetMode::Sequential));
        assert!(matches!(p.failure_policy, FailurePolicy::FailFast));
        assert_eq!(p.per_target_deadline, Duration::from_secs(60));
    }
}
