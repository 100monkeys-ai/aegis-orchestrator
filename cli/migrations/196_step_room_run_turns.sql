-- Migration 196: whose turn it is among the runs of one customer (AEGIS
-- ADR-152, Update step-order-2026-12-31; aegis-architecture ITEM-473).
--
-- The runs of a customer take turns for room on a server as customers do
-- (migration 146): the run whose steps hold the least goes first, and of two
-- that hold the same, the one that was given room longest ago.
-- `step_room_run_turn` remembers when a run was last given room. A line goes
-- once its run has ended, or after a day.
--
-- `step_room.ahead` is how many steps went before a waiting one when it last
-- asked, for the run's status. It is null until the step is told to wait.
--
-- Forward-only and idempotent; no stored row is changed.

CREATE TABLE IF NOT EXISTS step_room_run_turn (
    execution_id  UUID        PRIMARY KEY
        REFERENCES workflow_executions (id) ON DELETE CASCADE,
    given_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE step_room ADD COLUMN IF NOT EXISTS ahead BIGINT;
