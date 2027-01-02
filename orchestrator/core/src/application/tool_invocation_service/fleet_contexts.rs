// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the card of a fleet call says of its hosts: which they are, and which
//! of them may refuse it. A call that all of its hosts would refuse has no
//! card. The card of a daemon release names its hosts too.

use super::host_states::{approved_hosts, arg_json, APPROVED_HOSTS};
use super::ToolInvocationService;
use crate::application::host_state_service::{fleet_card, ApprovedHost};
use crate::domain::edge::EdgeTarget;
use crate::domain::tenant::TenantId;
use serde_json::{json, Value};

/// The tool that runs another tool on the hosts a target names.
pub(super) const FLEET_INVOKE: &str = "aegis.edge.fleet.invoke";

/// The line of such a card. The server writes it before the gate; it is no
/// argument of the call.
const MAY_REFUSE: &str = "hosts_that_may_refuse";

/// The lines that name the hosts, written the same way.
const HOSTS: &str = "hosts";

/// The refusal of an approved call whose card kept no list of its hosts, as
/// one made before cards had it.
pub(super) const NO_FLEET_HOSTS_KEPT: &str = "nothing was sent: this approval does not say which \
     hosts it is for, because its card was made before cards named them; ask for the call again";

/// The hosts a call is held to: those its card named once a person answered
/// it, and none for a call that asked nobody, whatever it carries.
pub(super) fn card_of(
    answered: bool,
    stored: Option<&Value>,
) -> Result<Option<Vec<ApprovedHost>>, String> {
    if !answered {
        return Ok(None);
    }
    match approved_hosts(stored)? {
        Some(card) => Ok(Some(card)),
        None => Err(NO_FLEET_HOSTS_KEPT.to_string()),
    }
}

impl ToolInvocationService {
    /// Write into `args` the hosts the call would reach now, for its person to
    /// read and for the approved call to keep to, over anything the caller
    /// gave. `tool_key` is the argument that names the tool; a daemon release
    /// has none. Refused when the target names no host, so nobody is asked. A
    /// call without a target or a tool is left to the tool, which says what is
    /// missing.
    pub(super) async fn show_hosts_of_call(
        &self,
        tenant: &TenantId,
        tool_key: Option<&str>,
        args: &mut Value,
    ) -> Result<(), String> {
        let Some(shown) = args.as_object_mut() else {
            return Ok(());
        };
        shown.remove(HOSTS);
        shown.remove(APPROVED_HOSTS);
        let Some(resolver) = self.edge_resolver.as_ref() else {
            return Ok(());
        };
        let target = arg_json(shown, "target").map(serde_json::from_value::<EdgeTarget>);
        let Some(Ok(target)) = target else {
            return Ok(());
        };
        let tool = tool_key.map(|key| shown.get(key).and_then(Value::as_str));
        let tool = match tool {
            Some(None) => return Ok(()),
            Some(tool) => tool,
            None => None,
        };
        let card = fleet_card(resolver, tenant, &target, tool).await?;
        shown.insert(HOSTS.to_string(), Value::String(card.hosts));
        shown.insert(APPROVED_HOSTS.to_string(), json!(card.approved));
        Ok(())
    }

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
