-- Migration 229: the scopes of the API key that started a run (aa ITEM-417).
--
-- A call on an API key is held to the scopes stored for the key. What the
-- call starts is held to the same scopes: a run, everything that run starts,
-- a schedule's later runs, and a call that waits for its approval.
--
-- key_scopes, on each of the four tables, is the list of scope names:
-- - a list: a key started it, and it may do only what the list names. An
--   empty list is a key that holds no scope.
-- - NULL: a signed-in person, a workload or the platform started it, or the
--   row was written before this migration. The two cannot be told apart
--   afterwards, and no backfill guesses. Every run a key starts from now on
--   stores a list.
--
-- Forward-only, additive and idempotent: running this again changes nothing.
-- No default, so no table is rewritten; no UPDATE or DELETE (pg_strict);
-- nothing needs a session (PgBouncer, transaction mode).

ALTER TABLE executions ADD COLUMN IF NOT EXISTS key_scopes TEXT[];

ALTER TABLE workflow_executions ADD COLUMN IF NOT EXISTS key_scopes TEXT[];

ALTER TABLE schedules ADD COLUMN IF NOT EXISTS key_scopes TEXT[];

ALTER TABLE tool_approval_requests ADD COLUMN IF NOT EXISTS key_scopes TEXT[];
