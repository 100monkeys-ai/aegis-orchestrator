-- Migration 227: the nodes an operator has drained (AEGIS ADR-152, Update
-- `node-drain-2027-01-01`).
--
-- A row stands from the order until an operator ends it. It is kept apart from
-- `cluster_nodes.status`, which a start, a registration and a leaving worker
-- overwrite or delete; while it stands, each of these writes `draining`. So
-- it names no row of `cluster_nodes`.
--
-- Forward-only and idempotent.

CREATE TABLE IF NOT EXISTS node_drains (
    node_id     UUID        PRIMARY KEY,
    ordered_by  TEXT        NOT NULL,
    ordered_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
