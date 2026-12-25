-- Migration 128: the room each server has for workflow steps (AEGIS ADR-152,
-- Update steps-by-size-2026-12-23; zaru ITEM-1939).
--
-- `step_room_lent` holds what a node lends to steps, written by its core at
-- each start: spec.node.resources, or what its container engine reports.
-- It is the one place that says how much room a server has for steps.
--
-- `step_room` holds one row for each container state that asked for room:
-- what it asked for and, once it has room, on which node. A row with no node
-- waits, in the order of `asked_at`. The row goes when the state ends. A row
-- whose run has ended counts for nothing, so a run that could not give its
-- room back holds none.
--
-- Forward-only, new tables only, and idempotent.

CREATE TABLE IF NOT EXISTS step_room_lent (
    node_id       UUID        PRIMARY KEY,
    cpu_millis    BIGINT      NOT NULL CHECK (cpu_millis >= 0),
    memory_bytes  BIGINT      NOT NULL CHECK (memory_bytes >= 0),
    lent_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS step_room (
    execution_id   UUID        NOT NULL
        REFERENCES workflow_executions (id) ON DELETE CASCADE,
    state_name     TEXT        NOT NULL,
    tenant_id      TEXT        NOT NULL,
    cpu_millis     BIGINT      NOT NULL CHECK (cpu_millis >= 0),
    memory_bytes   BIGINT      NOT NULL CHECK (memory_bytes >= 0),
    only_node_id   UUID,
    node_id        UUID,
    asked_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_asked_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (execution_id, state_name)
);
