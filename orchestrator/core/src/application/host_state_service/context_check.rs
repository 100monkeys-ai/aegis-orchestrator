// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Whether the hosts of a fleet call hold the security context it runs under,
//! asked before a person is. Each host declares its own contexts and refuses
//! a call under any other, so a yes to such a call would be spent on nothing.

use super::apply_card::{counted, cut, one_line, NAME_CHARS};
use super::HostStateService;
use crate::application::edge::fleet::resolver::{goes_through_a_hub, NamedHost, ResolvedHost};
use crate::domain::edge::{EdgeRouterError, EdgeTarget};
use crate::domain::shared_kernel::TenantId;

/// How many contexts of one host are named.
const CONTEXTS_NAMED: usize = 10;

impl HostStateService {
    /// What the card of a call of `tool` on `target` says of the hosts that
    /// may refuse it, because they do not hold `context` or have not said
    /// whether they do; none when all of them hold it. The refusal when the
    /// target names no edge host, or when every host it names is known to lack
    /// the context. A host that is away counts by what it said last.
    pub async fn check_context(
        &self,
        tenant: &TenantId,
        target: &EdgeTarget,
        tool: &str,
        context: &str,
    ) -> Result<Option<String>, String> {
        let unread = |e: EdgeRouterError| {
            format!("nobody was asked to approve this call, because its hosts are not known: {e}")
        };
        let named = self
            .resolver
            .named_hosts(tenant, target)
            .await
            .map_err(unread)?;
        let declared = self
            .resolver
            .declared_contexts(tenant)
            .await
            .map_err(unread)?;
        // A spoke that runs no edge is no host of a fleet call.
        let hosts: Vec<&NamedHost> = named.iter().filter(|h| h.enrolled_at.is_some()).collect();
        if hosts.is_empty() {
            return Err(
                "nobody was asked to approve this call, because it names no edge host of this \
                 workspace"
                    .to_string(),
            );
        }

        let shown_context = cut(context, NAME_CHARS);
        let mut lines = Vec::new();
        let mut lacking: Vec<&Vec<String>> = Vec::new();
        for host in &hosts {
            // What a hub runs for a host, it runs under its own contexts.
            let hub = match &host.reached {
                Some(ResolvedHost::Spoke(spoke)) if goes_through_a_hub(tool) => Some(spoke.hub),
                _ => None,
            };
            let edge = hub.unwrap_or(host.id);
            let held = declared.get(&edge).and_then(|held| held.as_ref());
            if held.is_some_and(|held| held.iter().any(|name| name == context)) {
                continue;
            }
            let mut line = format!("{} ({})", cut(&host.name, NAME_CHARS), host.id);
            if let Some(hub) = hub {
                line.push_str(&format!(", run by its hub {hub}"));
            }
            match held {
                Some(held) => {
                    lacking.push(held);
                    line.push_str(&format!(
                        ": does not hold the security context {shown_context:?}; it holds {}",
                        listed(held)
                    ));
                }
                None => line.push_str(&format!(
                    ": not known whether it holds the security context {shown_context:?}, because \
                     its edge daemon does not say; a newer one does"
                )),
            }
            lines.push(one_line(&line));
        }
        if lines.is_empty() {
            return Ok(None);
        }
        let told = counted("host", &lines);
        if lacking.len() < hosts.len() {
            return Ok(Some(told));
        }

        let in_all = |name: &&String| lacking.iter().all(|held| held.contains(*name));
        let common: Vec<String> = lacking[0].iter().filter(in_all).cloned().collect();
        let would_do = if hosts.len() > 1 && !common.is_empty() {
            one_line(&format!("All of them hold {}.", listed(&common)))
        } else {
            String::new()
        };
        let refusal = format!(
            "nobody was asked to approve this call and nothing was sent, because none of its hosts \
             holds the security context {shown_context:?}, under which it runs: {told}\n{would_do}"
        );
        Err(refusal.trim_end().to_string())
    }
}

/// The names of `contexts`, as many as are shown.
fn listed(contexts: &[String]) -> String {
    if contexts.is_empty() {
        return "none".to_string();
    }
    let shown = contexts.iter().take(CONTEXTS_NAMED);
    let mut names: Vec<String> = shown.map(|name| cut(name, NAME_CHARS)).collect();
    if contexts.len() > CONTEXTS_NAMED {
        names.push(format!("{} more", contexts.len() - CONTEXTS_NAMED));
    }
    names.join(", ")
}
