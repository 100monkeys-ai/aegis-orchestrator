-- Migration 213: the run that started a sub-workflow's run (aa ITEM-448,
-- AEGIS ADR-065).
--
-- workflow_executions.parent_execution_id is the run whose Subworkflow state
-- started this one. The orchestrator writes it when it records the child, and
-- counts by it how deep sub-workflows nest. NULL is a run no other run
-- started; every row written before this migration is one.
--
-- No foreign key: a parent's record can be deleted while its child remains.
--
-- Forward-only, additive and idempotent: running this again changes nothing.
-- No default, so the table is not rewritten; no UPDATE or DELETE (pg_strict);
-- nothing needs a session (PgBouncer, transaction mode).

ALTER TABLE workflow_executions ADD COLUMN IF NOT EXISTS parent_execution_id UUID;
