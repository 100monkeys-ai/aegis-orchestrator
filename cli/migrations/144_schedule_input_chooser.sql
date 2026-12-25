-- Migration 144: whether who chose a schedule's input is not known
-- (AEGIS ADR-164, zaru Q-127)
--
-- A workflow run records who chose its input. A schedule that a run made or
-- changed says no more of it than the run does, and its own runs say no more
-- than the schedule. A schedule from before this migration is its owner's.
--
-- Forward-only, a new column only, and idempotent.

ALTER TABLE schedules
    ADD COLUMN IF NOT EXISTS input_chooser_unknown BOOLEAN NOT NULL DEFAULT FALSE;
