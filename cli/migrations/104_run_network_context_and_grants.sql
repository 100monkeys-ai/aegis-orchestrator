-- Migration 104: a workflow run's security context on its record, and the
-- per-workflow any_public_host grants (AEGIS ADR-169 D2 and D10, and its
-- Updates of 2026-12-19 on the run's context and on where the grants live).
--
-- workflow_executions.security_context_name is the context the run started
-- under. The network layer bounds every step of the run by it, and reads it
-- only from here, never from a step's request. The daemon backfills the
-- rows written before this migration, from the tenant's tier (`zaru-<tier>`)
-- for a tenant run and `aegis-system-operator` for a system run, and then
-- sets the column NOT NULL, before it serves anything. A row whose context
-- it cannot determine stops the daemon, which names the row.
--
-- network_any_public_host_grants pairs a context with a workflow whose runs
-- may declare `any_public_host` although the context's own
-- `allow_any_public_host` is off. It is the grants' one source: the D10
-- migration writes a row for each workflow it rewrites (granted_by
-- 'migration:adr-169-d10'), and an operator narrows a grant by deleting its
-- row. A row naming a context the node does not configure grants nothing.
--
-- Forward-only, additive and idempotent: running this again changes
-- nothing. No UPDATE or DELETE (pg_strict); nothing needs a session
-- (PgBouncer, transaction mode).

ALTER TABLE workflow_executions ADD COLUMN IF NOT EXISTS security_context_name TEXT;

CREATE TABLE IF NOT EXISTS network_any_public_host_grants (
    context_name TEXT NOT NULL,
    workflow_id UUID NOT NULL REFERENCES workflows(id) ON DELETE CASCADE,
    granted_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    granted_by TEXT NOT NULL,
    PRIMARY KEY (context_name, workflow_id)
);
