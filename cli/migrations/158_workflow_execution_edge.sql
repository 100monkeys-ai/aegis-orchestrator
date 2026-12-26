-- Migration 158: the edge host a run was placed on (zaru ITEM-907)
--
-- An isolated run that an edge host carries stays on that host to its end.
-- The run's record names it from the placement on, and no later save changes
-- or clears it. NULL is a run on the hosted servers, and every run from
-- before this migration.
--
-- No foreign key: the record of a run outlives the host's enrolment.
--
-- Forward-only, a new column only, and idempotent.

ALTER TABLE workflow_executions
    ADD COLUMN IF NOT EXISTS edge_id UUID;
