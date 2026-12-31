-- Migration 206: a row for each step of an agent run (aegis-architecture
-- ITEM-642)
--
-- An agent run keeps every step it takes: the tool, its arguments and all it
-- answered. The steps were stored inside `executions.iterations`, so storing
-- one step wrote the whole run again. Here each step has a row of its own,
-- whole as it is, and is written once.
--
-- `step` is the step as `executions.iterations[].trajectory[]` holds one;
-- `iteration` is the try's number and `step_index` the step's place in it,
-- from 0. `step_sha256` is core's digest of the step, by which a write tells
-- a step that is stored already from one that changed. The rows of a run go
-- with it.
--
-- Nothing stored is moved: a run written before this keeps its steps in
-- `executions.iterations` and is read from there. Forward-only and lossless;
-- safe to run again.

CREATE TABLE IF NOT EXISTS execution_steps (
    execution_id  UUID        NOT NULL REFERENCES executions(id) ON DELETE CASCADE,
    tenant_id     TEXT        NOT NULL,
    iteration     INTEGER     NOT NULL,
    step_index    INTEGER     NOT NULL,
    step          JSONB       NOT NULL,
    step_sha256   TEXT        NOT NULL,
    stored_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (execution_id, iteration, step_index)
);
