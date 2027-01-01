-- Migration 224: a due time that fell in a suspension (AEGIS ADR-111, Update
-- `a-plan-ends-2026-12-23`, E4).
--
-- schedule_fires.outcome gains `skipped_suspended`: the schedule's workspace
-- was suspended when the time came, so nothing was started, then or later.
--
-- Forward-only: the CHECK is widened (every value it allowed is still
-- allowed) and no existing row is touched. Idempotent: running it again over
-- a migrated schema changes nothing.

ALTER TABLE schedule_fires DROP CONSTRAINT IF EXISTS schedule_fires_outcome_check;
ALTER TABLE schedule_fires ADD CONSTRAINT schedule_fires_outcome_check CHECK (outcome IN
    ('starting', 'started', 'refused', 'skipped_paused', 'skipped_overlap',
     'skipped_suspended'));
