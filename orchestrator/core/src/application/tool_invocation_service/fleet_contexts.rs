// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the card of a fleet call says of the hosts that may refuse it. A call
//! that all of its hosts would refuse has no card.

use super::host_states::arg_json;
use super::ToolInvocationService;
use crate::domain::edge::EdgeTarget;
use crate::domain::tenant::TenantId;
use serde_json::Value;

/// The tool that runs another tool on the hosts a target names.
pub(super) const FLEET_INVOKE: &str = "aegis.edge.fleet.invoke";

/// The line of such a card. The server writes it before the gate; it is no
/// argument of the call.
const MAY_REFUSE: &str = "hosts_that_may_refuse";

impl ToolInvocationService {
    /// Write into `args`, which the call's card shows, the hosts that may
    /// refuse the call because they lack `context` or do not say; what the
    /// caller wrote there is removed. `tool_key` is the argument that names
    /// the tool. Refused when none of the hosts can run it, so no person is
    /// asked about it. A call without a target or a tool is left to the tool,
    /// which says what is missing.
    pub(super) async fn show_hosts_that_may_refuse(
        &self,
        tenant: &TenantId,
        tool_key: &str,
        context: &str,
        args: &mut Value,
    ) -> Result<(), String> {
        let Some(shown) = args.as_object_mut() else {
            return Ok(());
        };
        shown.remove(MAY_REFUSE);
        let Some(hosts) = self.host_state_service.as_ref() else {
            return Ok(());
        };
        let target = arg_json(shown, "target").map(serde_json::from_value::<EdgeTarget>);
        let (Some(Ok(target)), Some(tool)) = (target, shown.get(tool_key).and_then(Value::as_str))
        else {
            return Ok(());
        };
        let told = hosts.check_context(tenant, &target, tool, context).await?;
        if let Some(may_refuse) = told {
            shown.insert(MAY_REFUSE.to_string(), Value::String(may_refuse));
        }
        Ok(())
    }
}
