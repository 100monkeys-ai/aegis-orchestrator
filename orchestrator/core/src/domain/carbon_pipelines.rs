// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Whose Carbon pipelines this node runs
//!
//! The node's configuration (`spec.carbon_pipelines`) may list the workspaces
//! whose Carbon pipelines run in this node's own room. Without the setting
//! there is no limit; with it, only the listed workspaces' run, and an empty
//! list means nobody's.
//!
//! A run is a Carbon pipeline's by what its starter's verified token said,
//! never by the run's input. Any other run, a person's, a schedule's or
//! another CI's, is not held to the list. Nor does a run inside a pipeline's
//! run need a check of its own: it starts in the same workspace, and only
//! once the pipeline's own run was let in.
//!
//! The list is about this node's room. A run placed on an edge host of its
//! own workspace (AEGIS ADR-117, Update of 2026-12-23) uses none of it, so
//! the start asks the list only for a run that our servers are to hold: one
//! that names no runner, and one that they are to take over from its runner.

use crate::domain::iam::{IdentityKind, UserIdentity};
use crate::domain::node_config::CarbonPipelinesConfig;
use crate::domain::shared_kernel::TenantId;
use crate::domain::workload_identity::CARBON_FORGE_ISSUER;
use crate::domain::workload_identity_exchange::WorkloadInitiator;

/// How the subject of every Carbon Forge token begins (Carbon ADR-0217).
const CARBON_FORGE_SUBJECT: &str = "carbon-forge:";

/// The refusal of a pipeline whose workspace is not listed.
pub const NOT_RUN_HERE_YET: &str = "Carbon pipelines of this workspace cannot run on our servers yet, so keep running its checks and builds where they run today.";

/// Whose Carbon pipelines this node runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CarbonPipelines {
    /// The listed workspaces' tenants. `None`: no limit.
    tenants: Option<Vec<String>>,
}

impl CarbonPipelines {
    /// The rule `config`, the node's `spec.carbon_pipelines`, sets.
    pub fn new(config: Option<&CarbonPipelinesConfig>) -> Result<Self, String> {
        let Some(config) = config else {
            return Ok(Self::default());
        };
        for tenant in &config.tenants {
            TenantId::new(tenant.as_str())
                .map_err(|e| format!("spec.carbon_pipelines: '{tenant}' is no tenant: {e}"))?;
        }
        Ok(Self {
            tenants: Some(config.tenants.clone()),
        })
    }

    /// Whether a run that `identity` starts in `tenant` may use this node's
    /// room, or the sentence it is refused with. `workload` is the caller's
    /// attested workload, never a field of the run's input.
    pub fn admit(
        &self,
        tenant: &TenantId,
        identity: Option<&UserIdentity>,
        workload: Option<&WorkloadInitiator>,
    ) -> Result<(), String> {
        let Some(listed) = &self.tenants else {
            return Ok(());
        };
        if !of_a_pipeline(identity, workload) || listed.iter().any(|own| own == tenant.as_str()) {
            return Ok(());
        }
        Err(NOT_RUN_HERE_YET.to_string())
    }
}

/// Whether a Carbon pipeline starts the run. A workload that does not say
/// where its token came from counts as one.
fn of_a_pipeline(identity: Option<&UserIdentity>, workload: Option<&WorkloadInitiator>) -> bool {
    let Some(workload) = workload else {
        return matches!(
            identity.map(|identity| &identity.identity_kind),
            Some(IdentityKind::Workload { .. })
        );
    };
    let said = |claim: &str| workload.src.get(claim).and_then(serde_json::Value::as_str);
    said("iss").is_none_or(|issuer| issuer == CARBON_FORGE_ISSUER)
        || said("sub").is_some_and(|subject| subject.starts_with(CARBON_FORGE_SUBJECT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::workload_identity_exchange::MachineTokenBinding;
    use serde_json::{json, Value};

    fn listing(tenants: &[&str]) -> CarbonPipelines {
        let tenants = tenants.iter().map(|t| t.to_string()).collect();
        CarbonPipelines::new(Some(&CarbonPipelinesConfig { tenants })).unwrap()
    }

    fn workload(src: Value) -> WorkloadInitiator {
        WorkloadInitiator {
            binding: MachineTokenBinding {
                id: uuid::Uuid::nil(),
                revision: 1,
            },
            issuer: uuid::Uuid::nil(),
            src,
        }
    }

    fn tenant(slug: &str) -> TenantId {
        TenantId::new(slug).unwrap()
    }

    #[test]
    fn a_pipeline_runs_where_its_workspace_is_listed() {
        let pipeline = workload(json!({
            "iss": CARBON_FORGE_ISSUER,
            "sub": "carbon-forge:instance:i:workspace:w:tree:t:pipeline:ci",
        }));
        let ask = |rule: &CarbonPipelines, slug: &str| {
            rule.admit(&tenant(slug), None, Some(&pipeline)).is_ok()
        };
        assert!(ask(&CarbonPipelines::default(), "t-any"));
        assert!(ask(&CarbonPipelines::new(None).unwrap(), "t-any"));
        let rule = listing(&["t-one", "t-two"]);
        assert!(ask(&rule, "t-two"));
        assert!(!ask(&rule, "t-three"));
        assert!(!ask(&listing(&[]), "t-one"));
        assert_eq!(
            rule.admit(&tenant("t-three"), None, Some(&pipeline)),
            Err(NOT_RUN_HERE_YET.to_string())
        );
    }

    /// The verified token says whose run it is. A workload whose source is
    /// not on record counts as a pipeline, so a lost record opens nothing.
    #[test]
    fn a_run_is_a_pipelines_by_its_starters_token() {
        let rule = listing(&[]);
        let here = tenant("t-one");
        let admits = |src: Value| rule.admit(&here, None, Some(&workload(src))).is_ok();
        assert!(!admits(json!({ "iss": CARBON_FORGE_ISSUER })));
        assert!(!admits(json!({
            "iss": "https://staging.example",
            "sub": "carbon-forge:instance:i",
        })));
        assert!(!admits(json!({})));
        assert!(admits(json!({
            "iss": "https://token.actions.githubusercontent.com",
            "sub": "repo:acme/app:ref:refs/heads/main",
        })));

        let unnamed = workload(json!({})).identity("machine", &here);
        assert!(rule.admit(&here, Some(&unnamed), None).is_err());
        let service = UserIdentity::internal_service("webhook");
        assert!(rule.admit(&here, Some(&service), None).is_ok());
        assert!(rule.admit(&here, None, None).is_ok());
    }

    /// The list is written out, and holds tenants.
    #[test]
    fn a_list_that_is_missing_or_names_no_tenant_is_refused() {
        assert!(serde_yaml::from_str::<CarbonPipelinesConfig>("{}").is_err());
        assert!(serde_yaml::from_str::<CarbonPipelinesConfig>("{ tenant: [t-one] }").is_err());
        let empty: CarbonPipelinesConfig = serde_yaml::from_str("{ tenants: [] }").unwrap();
        assert!(empty.tenants.is_empty());
        let config = CarbonPipelinesConfig {
            tenants: vec!["Not A Tenant".to_string()],
        };
        let refused = CarbonPipelines::new(Some(&config)).unwrap_err();
        assert!(refused.contains("spec.carbon_pipelines"), "{refused}");
    }
}
