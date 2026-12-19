-- Migration 095: who started a run, and the workload behind a call waiting
-- for its approval (AEGIS ADR-164 W9, W12).
--
-- A SEAL session attested by an exchanged machine token acts as a workload
-- identity: no person, a binding, and the CI run that holds the token. Its
-- gated calls, and the gated steps of every run it starts, wait for a person
-- of the workspace and never pass on a standing allow.
--
-- - tool_approval_requests.workload_initiator: the binding (id, revision),
--   the issuer and the source claims (`src`: repository, commit, run URL) of
--   the workload whose call waits. NULL for a person's call, which is
--   answered by its `user_sub` exactly as before.
-- The kind of the person in workflow_executions.initiating_user_sub is
-- migration 097's initiating_identity_kind; a workload's run records its
-- kind there.
-- - workflow_executions.workload_initiator and executions.workload_initiator:
--   the workload that started the run, in the shape above, set only from the
--   attested session and inherited by every run and execution it starts.
--
-- No backfill: a row written before this migration holds NULL in each and
-- behaves exactly as before.
--
-- Forward-only, additive and idempotent: running this again changes
-- nothing. No UPDATE or DELETE (pg_strict); nothing needs a session
-- (PgBouncer, transaction mode).

ALTER TABLE tool_approval_requests ADD COLUMN IF NOT EXISTS workload_initiator JSONB;

ALTER TABLE workflow_executions ADD COLUMN IF NOT EXISTS workload_initiator JSONB;

ALTER TABLE executions ADD COLUMN IF NOT EXISTS workload_initiator JSONB;
