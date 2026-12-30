// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What of a workflow's services keeps its run off an edge host (ADR-117,
//! Update of 2026-12-30 on services, item 6; DEC-117 clause 15; zaru
//! ITEM-907). It is asked when a run is placed, before anything starts.

use crate::domain::edge::{EdgeCapabilities, EDGE_SERVICES_TOOL};
use crate::domain::edge_run::service_refusal;
use crate::domain::workflow::Workflow;

/// Why a run of `workflow` may not be placed on the edge host that declares
/// `host`, in a sentence, or `None` where its services are no reason.
pub fn services_refusal(workflow: &Workflow, host: &EdgeCapabilities) -> Option<String> {
    let runs_services = host
        .local_tools
        .iter()
        .any(|tool| tool == EDGE_SERVICES_TOOL);
    // By name, so that the same workflow is refused with the same sentence.
    let mut states: Vec<_> = workflow.spec.states.iter().collect();
    states.sort_by(|(a, _), (b, _)| a.as_str().cmp(b.as_str()));
    for (name, state) in states {
        for service in &state.services {
            let why = if runs_services {
                service_refusal(service)
            } else {
                Some("the host's version of `aegis` runs no services".to_string())
            };
            if let Some(why) = why {
                return Some(format!(
                    "Service {} of state {name} cannot run on the edge host: {why}; nothing was started",
                    service.name
                ));
            }
        }
    }
    None
}
