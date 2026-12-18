// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Writing a platform-wide definition (AEGIS security-audits/020)
//!
//! A global workflow or agent is one every tenant resolves and runs: a run
//! of `builtin-workflow-generator` in any tenant runs the global row of that
//! name. So only an operator writes one. Registering with a global scope,
//! overwriting a global row, updating or deleting a global agent, and
//! changing a definition's scope to or from global are each refused, 403 and
//! [`GLOBAL_SCOPE_OPERATOR_ONLY`], to every other identity: a tenant user, a
//! consumer user and a service account alike. The daemon's own seeding of
//! the built-ins at boot writes in process and is not a request.
//!
//! Every global write that is carried out appends one row to
//! `admin_audit_log` (migration 003): who wrote it, what, at which version,
//! and whether it overwrote ([`GlobalScopeAuditRow`]).

use async_trait::async_trait;

/// The sentence a non-operator's global write is refused with.
pub const GLOBAL_SCOPE_OPERATOR_ONLY: &str = "Only an operator may write a global workflow or \
agent: registering one with a global scope, overwriting, updating or deleting one, and changing \
a definition's scope to or from global are refused. Save it in your own tenant's scope instead.";

/// Refuse a write that `writes_global` unless the writer is an operator.
pub fn refuse_global_write_unless_operator(
    writes_global: bool,
    operator: bool,
) -> Result<(), &'static str> {
    if writes_global && !operator {
        return Err(GLOBAL_SCOPE_OPERATOR_ONLY);
    }
    Ok(())
}

/// The global writes an audit row records, as `admin_audit_log.action`
/// spells them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalScopeAction {
    /// A workflow registered with a global scope, a new row or an overwrite.
    WorkflowRegister,
    /// A workflow's scope changed to or from global.
    WorkflowScopeChange,
    /// An agent deployed with a global scope, a new row or an overwrite.
    AgentRegister,
    /// An agent's scope changed to or from global.
    AgentScopeChange,
    /// A global agent's manifest updated.
    AgentUpdate,
    /// A global agent deleted.
    AgentDelete,
}

impl GlobalScopeAction {
    /// The action as `admin_audit_log.action` stores it.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WorkflowRegister => "global_workflow_register",
            Self::WorkflowScopeChange => "global_workflow_scope_change",
            Self::AgentRegister => "global_agent_register",
            Self::AgentScopeChange => "global_agent_scope_change",
            Self::AgentUpdate => "global_agent_update",
            Self::AgentDelete => "global_agent_delete",
        }
    }
}

impl std::fmt::Display for GlobalScopeAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One `admin_audit_log` row about a global write.
#[derive(Debug, Clone, PartialEq)]
pub struct GlobalScopeAuditRow {
    /// The writer's `sub`, or the requester's user id.
    pub actor_id: String,
    pub action: GlobalScopeAction,
    /// `workflow:<name>@<version>` or `agent:<name>@<version>`.
    pub target_resource: String,
    /// `name`, `version`, `force`, and for a scope change `from` and `to`.
    pub after_state: serde_json::Value,
}

impl GlobalScopeAuditRow {
    /// A row about the workflow `name` at `version`.
    pub fn workflow(
        actor_id: impl Into<String>,
        action: GlobalScopeAction,
        name: &str,
        version: &str,
        force: bool,
        scope_change: Option<(&str, &str)>,
    ) -> Self {
        Self::of(
            "workflow",
            actor_id,
            action,
            name,
            version,
            force,
            scope_change,
        )
    }

    /// A row about the agent `name` at `version`.
    pub fn agent(
        actor_id: impl Into<String>,
        action: GlobalScopeAction,
        name: &str,
        version: &str,
        force: bool,
        scope_change: Option<(&str, &str)>,
    ) -> Self {
        Self::of(
            "agent",
            actor_id,
            action,
            name,
            version,
            force,
            scope_change,
        )
    }

    fn of(
        kind: &str,
        actor_id: impl Into<String>,
        action: GlobalScopeAction,
        name: &str,
        version: &str,
        force: bool,
        scope_change: Option<(&str, &str)>,
    ) -> Self {
        let mut state = serde_json::json!({
            "name": name,
            "version": version,
            "force": force,
        });
        if let Some((from, to)) = scope_change {
            state["from"] = serde_json::Value::String(from.to_string());
            state["to"] = serde_json::Value::String(to.to_string());
        }
        Self {
            actor_id: actor_id.into(),
            action,
            target_resource: format!("{kind}:{name}@{version}"),
            after_state: state,
        }
    }
}

/// Where global-write audit rows are appended: `admin_audit_log` in
/// production (`PostgresGlobalScopeAuditSink`), in process for tests and for
/// a daemon run without a database (`InMemoryGlobalScopeAuditSink`).
#[async_trait]
pub trait GlobalScopeAuditSink: Send + Sync {
    /// Append `row`. An error means the row was not written.
    async fn append(&self, row: &GlobalScopeAuditRow) -> anyhow::Result<()>;
}

/// Append the row of a global write already carried out: a failed write is
/// logged at error naming the action and the target, and the write stands.
pub async fn append_after_write(sink: &dyn GlobalScopeAuditSink, row: GlobalScopeAuditRow) {
    if let Err(e) = sink.append(&row).await {
        tracing::error!(
            action = %row.action,
            target = %row.target_resource,
            error = %e,
            "the global-scope audit row was not written"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_global_write_is_refused_to_a_non_operator_with_the_sentence() {
        assert_eq!(
            refuse_global_write_unless_operator(true, false),
            Err(GLOBAL_SCOPE_OPERATOR_ONLY)
        );
    }

    #[test]
    fn an_operator_writes_global_and_anyone_writes_their_own_scope() {
        assert_eq!(refuse_global_write_unless_operator(true, true), Ok(()));
        assert_eq!(refuse_global_write_unless_operator(false, false), Ok(()));
        assert_eq!(refuse_global_write_unless_operator(false, true), Ok(()));
    }

    #[test]
    fn a_row_names_the_writer_the_definition_its_version_and_force() {
        let row = GlobalScopeAuditRow::workflow(
            "op-1",
            GlobalScopeAction::WorkflowRegister,
            "builtin-workflow-generator",
            "1.0.1",
            true,
            None,
        );
        assert_eq!(row.actor_id, "op-1");
        assert_eq!(row.action.as_str(), "global_workflow_register");
        assert_eq!(
            row.target_resource,
            "workflow:builtin-workflow-generator@1.0.1"
        );
        assert_eq!(
            row.after_state,
            serde_json::json!({"name": "builtin-workflow-generator", "version": "1.0.1", "force": true})
        );
        let change = GlobalScopeAuditRow::agent(
            "op-1",
            GlobalScopeAction::AgentScopeChange,
            "a",
            "2",
            false,
            Some(("tenant", "global")),
        );
        assert_eq!(change.after_state["from"], "tenant");
        assert_eq!(change.after_state["to"], "global");
        assert_eq!(change.target_resource, "agent:a@2");
    }
}
