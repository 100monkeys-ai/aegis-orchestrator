// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A command or a checkout on a host whose own edge is away, run through the
//! host's live hub (ADR-157 clause 29).
//!
//! The hub is sent `ssh.host.run`: the tool, its arguments as the host's own
//! edge takes them, and the spoke entry with its key, read for this run. It
//! goes under the same security context and for the same principal as the
//! call on the host's own edge would. The host's record names the hub, and
//! holds neither the key nor a secret of the command.

use std::collections::HashMap;

use super::*;
use crate::domain::edge_spoke::SSH_HOST_RUN;
use crate::domain::workspace_secrets::{scrub_lines, SecretRef};

/// The most bytes of a hub's record of its session that a host's record
/// keeps. A longer one is not told: the route names the hub all the same.
const SESSION_MOST: usize = 8 * 1024;

/// What a command or a checkout answered through a hub.
#[derive(Debug, Clone)]
pub struct ThroughHub {
    /// The host's outcome, under the id of its own edge, with its route. Its
    /// report holds the hub's record of the session as `ssh_session`.
    pub run: HostRun,
    /// The hub it went through.
    pub hub: NodeId,
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// The values a call through a hub carried, which no record holds.
struct Hidden {
    /// The spoke's SSH key.
    keys: BTreeMap<String, String>,
    /// The secrets of the command.
    step: HashMap<SecretRef, String>,
}

impl Hidden {
    /// `text` without them. It is not cut here: a cut comes after.
    fn out_of(&self, text: String) -> String {
        match redact_secrets(&Value::String(text), &self.keys) {
            Value::String(text) => scrub_lines(&text, &self.step),
            _ => String::new(),
        }
    }

    /// What a host's record keeps of the hub's structured answer to `tool`:
    /// the session's record where it is short, and a checkout's report. A
    /// command has no report, whatever its hub sends.
    fn report(&self, tool: &str, result: Option<Value>) -> Option<Value> {
        let Some(Value::Object(mut told)) = result.map(|r| redact_secrets(&r, &self.keys)) else {
            return None;
        };
        let session = told.remove("ssh_session");
        if tool == "cmd.run" {
            told.clear();
        }
        let fits = |session: &Value| session.to_string().len() <= SESSION_MOST;
        if let Some(session) = session.filter(fits) {
            told.insert("ssh_session".to_string(), session);
        }
        (!told.is_empty()).then_some(Value::Object(told))
    }
}

impl HostStateService {
    /// Run `tool`, a command or a checkout, with `args` on the host that
    /// `spoke` leads to, through the spoke's hub, under `context` and for
    /// `principal`, within `deadline`. The hub counts only as it was enrolled
    /// when the spoke was registered with it: one enrolled again is sent
    /// nothing, and the host's record says why. A hub whose daemon has no
    /// such tool is sent nothing either, and is named with what would help.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_through_hub(
        &self,
        tenant: &TenantId,
        spoke: &Spoke,
        tool: &str,
        args: &Value,
        context: &str,
        deadline: Duration,
        principal: &HostStatePrincipal,
    ) -> ThroughHub {
        let host = spoke.daemon.unwrap_or(spoke.id);
        let route = format!(
            "reached over SSH through hub {}, because the host's own edge {host} is away",
            spoke.hub
        );
        let mut out = ThroughHub {
            run: HostRun {
                node_id: host.to_string(),
                route: Some(route),
                ..HostRun::default()
            },
            hub: spoke.hub,
            exit_code: -1,
            stdout: String::new(),
            stderr: String::new(),
        };
        let key_name = format!("ssh_key:{}", spoke.name);
        let key = match self.key_for_hub(tenant, &key_name, spoke).await {
            Ok(key) => key,
            Err(e) => {
                out.run.error = Some(e.to_string());
                return out;
            }
        };
        let sent = serde_json::json!({
            "tool": tool,
            "args": args,
            "spoke": spoke_access(spoke, &key),
        });
        let Ok(sent) = crate::application::edge::json_value_to_prost_struct(sent) else {
            out.run.error = Some("nothing was sent: the call's arguments are no object".into());
            return out;
        };
        let hidden = Hidden {
            keys: BTreeMap::from([(key_name, key)]),
            step: errors_told::step_secrets(args),
        };
        let inv = FleetInvocation {
            fleet_command_id: FleetCommandId::new(),
            tenant_id: tenant.clone(),
            tool_name: SSH_HOST_RUN.to_string(),
            args: sent,
            security_context_name: context.to_string(),
            user_seal_envelope: principal_envelope(principal, tenant, context.to_string()),
            resolved: vec![spoke.hub],
            policy: FleetDispatchPolicy {
                mode: FleetMode::Sequential,
                failure_policy: FailurePolicy::FailFast,
                per_target_deadline: deadline,
                ..FleetDispatchPolicy::default()
            },
        };
        let mut events = self.dispatcher.clone().spawn(inv);
        let mut answered = false;
        while let Some(event) = events.recv().await {
            match event {
                FleetEvent::Started { skipped, .. } => {
                    if let Some((_, why)) = skipped.into_iter().next() {
                        out.run.error = Some(why);
                    }
                }
                FleetEvent::NodeCompleted {
                    ok,
                    exit_code,
                    error_kind,
                    error_message,
                    result,
                    stdout,
                    stderr,
                    ..
                } => {
                    answered = true;
                    out.run.ok = ok;
                    out.exit_code = exit_code;
                    out.stdout = hidden.out_of(stdout);
                    out.stderr = hidden.out_of(stderr);
                    out.run.error = (!ok).then(|| {
                        let why = error_message.or(error_kind);
                        let why = why.unwrap_or_else(|| "failed".into());
                        if why.contains(OLD_DAEMON_REFUSAL) {
                            OLD_DAEMON.to_string()
                        } else {
                            errors_told::cut(hidden.out_of(why))
                        }
                    });
                    out.run.report = hidden.report(tool, result);
                }
                FleetEvent::Done { .. } | FleetEvent::Cancelled { .. } => break,
                _ => {}
            }
        }
        if !answered && out.run.error.is_none() {
            out.run.error = Some(format!("hub {} was not reached", spoke.hub));
        }
        out
    }
}
