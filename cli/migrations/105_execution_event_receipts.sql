-- 105_execution_event_receipts.sql
--
-- ExecutionEvents (AEGIS ADR-170 D2): the temporal worker numbers each run's
-- events from 1 with no gaps and retries each until it is answered. A
-- receipt is claimed before an event is applied, only once the event before
-- it is applied, and marked applied after; a claim never applied is taken
-- over once it is stale. A step's output chunks are received once per
-- (state visit, step, attempt, sequence) (ADR-050 Update E5).

CREATE TABLE IF NOT EXISTS execution_event_receipts (
    execution_id UUID NOT NULL,
    sequence BIGINT NOT NULL,
    claimed_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    applied_at TIMESTAMPTZ,
    PRIMARY KEY (execution_id, sequence)
);

CREATE TABLE IF NOT EXISTS container_run_output_receipts (
    execution_id UUID NOT NULL,
    state_name TEXT NOT NULL,
    visit BIGINT NOT NULL,
    step_name TEXT NOT NULL,
    attempt BIGINT NOT NULL,
    sequence BIGINT NOT NULL,
    received_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (execution_id, state_name, visit, step_name, attempt, sequence)
);
