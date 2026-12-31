// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a tool that starts a run answers when the run did not start.

use serde_json::Value;

use crate::domain::rate_limit::RateLimitExceeded;
use crate::domain::tenancy::PlanQuotaReached;

/// The answer of `tool` to a start that failed with `e`: `sentence`, or, for
/// a start a plan's limit refused, the refusal's own sentence and its fields
/// (AEGIS ADR-072 §9), so a page or an MCP client can say which limit, when
/// to come back and what allows more without reading the sentence.
pub(super) fn start_refused(tool: &str, sentence: String, e: &anyhow::Error) -> Value {
    let refusal = e.chain().find_map(|cause| {
        if let Some(limited) = cause.downcast_ref::<RateLimitExceeded>() {
            return Some((
                limited.answer_fields(chrono::Utc::now()),
                limited.to_string(),
            ));
        }
        let reached = cause.downcast_ref::<PlanQuotaReached>()?;
        Some((reached.answer_fields(), reached.to_string()))
    });
    match refusal {
        Some((mut answer, said)) => {
            answer["tool"] = tool.into();
            answer["error"] = said.into();
            answer
        }
        None => serde_json::json!({ "tool": tool, "error": sentence }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::rate_limit::{RateLimitBucket, RateLimitResourceType, RateLimitScope};
    use crate::domain::tenant::TenantId;

    const OWN: &str = "u-5d0f6c1e8a434f0b9c2e7b1a3e9d4c55";

    /// zaru ITEM-2023: the refusal reaches the caller as fields and as its
    /// own sentence, under whatever context the start added, with no id.
    #[test]
    fn a_start_a_limit_refused_answers_the_limit_and_no_id() {
        let refused: anyhow::Error = RateLimitExceeded {
            resource_type: RateLimitResourceType::AgentExecution,
            scope: RateLimitScope::Tenant {
                tenant_id: TenantId::from_realm_slug(OWN).unwrap(),
            },
            bucket: Some(RateLimitBucket::Hourly),
            limit: 5,
            remaining: 0,
            retry_after_seconds: 2_712,
        }
        .into();
        let answer = start_refused(
            "aegis.task.execute",
            format!("Failed to start task execution: {refused}"),
            &refused.context("starting the run"),
        );
        assert_eq!(answer["tool"], "aegis.task.execute", "{answer}");
        assert_eq!(answer["code"], "rate_limited", "{answer}");
        assert_eq!(answer["resource_type"], "agent_execution", "{answer}");
        assert_eq!(answer["bucket"], "hourly", "{answer}");
        assert_eq!(answer["limit"], 5, "{answer}");
        assert_eq!(answer["retry_after_seconds"], 2_712, "{answer}");
        assert!(answer["resets_at"].is_string(), "{answer}");
        assert_eq!(answer["next_plan"]["name"], "Pro", "{answer}");
        assert!(
            answer["error"]
                .as_str()
                .is_some_and(|said| said.starts_with("Rate limit exceeded: this workspace's")),
            "{answer}"
        );
        assert!(!answer.to_string().contains(OWN), "{answer}");
    }

    /// zaru ITEM-2023: so does a start refused because as many are going as
    /// the plan allows at once.
    #[test]
    fn a_start_past_the_plans_runs_at_once_answers_the_cap() {
        let refused: anyhow::Error = crate::domain::tenancy::PlanQuotaReached {
            kind: crate::domain::tenancy::TenantQuotaKind::ConcurrentExecutions,
            current: 2,
            limit: 2,
            team: false,
        }
        .into();
        let answer = start_refused("aegis.task.execute", String::new(), &refused);
        assert_eq!(answer["tool"], "aegis.task.execute", "{answer}");
        assert_eq!(answer["code"], "quota_exceeded", "{answer}");
        assert_eq!(answer["limit"], 2, "{answer}");
        assert_eq!(answer["error"], refused.to_string(), "{answer}");
    }

    #[test]
    fn any_other_failed_start_answers_its_sentence_alone() {
        let failed = anyhow::anyhow!("no node is free");
        assert_eq!(
            start_refused(
                "aegis.task.execute",
                format!("Failed to start task execution: {failed}"),
                &failed
            ),
            serde_json::json!({
                "tool": "aegis.task.execute",
                "error": "Failed to start task execution: no node is free",
            })
        );
    }
}
