-- Migration 166: the run an edge host has now (zaru ITEM-907)
--
-- A host takes one run at a time, so each claim of a host asks which run that
-- has not ended has it.
--
-- Forward-only, a new index only, and idempotent.

CREATE INDEX IF NOT EXISTS workflow_executions_edge_now
    ON workflow_executions (edge_id)
    WHERE edge_id IS NOT NULL AND status IN ('pending', 'running');
