-- The starts of workflow runs that are under way (zaru ITEM-2054): what each
-- is doing before its run has steps. A row lives from the run's acceptance to
-- its handover to the workflow engine or its failure, and is told again at
-- least every 30 seconds; one that stays silent for minutes belonged to a
-- server that is gone.
CREATE TABLE IF NOT EXISTS workflow_starts (
    execution_id UUID PRIMARY KEY,
    tenant_id    TEXT NOT NULL,
    -- The attempt that owns the start; a later one takes it over.
    attempt      UUID NOT NULL,
    phase        TEXT NOT NULL,
    phase_since  TIMESTAMPTZ NOT NULL,
    files_done   BIGINT,
    files_total  BIGINT,
    told_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
