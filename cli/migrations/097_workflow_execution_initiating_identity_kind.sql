-- What kind of identity started a workflow execution, when a person did: a
-- tenant user, a consumer or an operator, as the orchestrator's IdentityKind
-- in JSON; never a service account (AEGIS security-audits/015). An agent
-- state the Temporal worker starts is judged as this kind, so a manifest's
-- aegis-tenant-* context runs only for a workflow a tenant user started.
-- Set once and never cleared. NULL on a system-started workflow and on rows
-- written before this migration: such a workflow has no tenant user behind it.
ALTER TABLE workflow_executions ADD COLUMN IF NOT EXISTS initiating_identity_kind JSONB;
