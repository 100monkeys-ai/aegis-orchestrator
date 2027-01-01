-- Migration 214: how many runs a started run has below it (aa ITEM-537).
--
-- workflow_executions.child_runs counts, on the row of a run that no other run
-- started, every sub-workflow run recorded below it, on every level. The
-- orchestrator raises it in the transaction that records the child, with this
-- row locked, so children told of at the same moment are counted one after the
-- other. It is never lowered: a child that has ended still counts.
--
-- Every row written before this migration has 0, which is right: no child run
-- was recorded before migration 213.
--
-- Forward-only, additive and idempotent: running this again changes nothing.
-- A constant default does not rewrite the table; no UPDATE or DELETE
-- (pg_strict); nothing needs a session (PgBouncer, transaction mode).

ALTER TABLE workflow_executions ADD COLUMN IF NOT EXISTS child_runs INTEGER NOT NULL DEFAULT 0;
