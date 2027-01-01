-- Migration 222: the versions of a node's configuration (AEGIS ADR-061).
--
-- Each row is the configuration stored for one node, the global layer and the
-- node's own merged, of both kinds, under a number that grows by one whenever
-- that content changes. `distributed_at`: when it was sent to the node. The
-- version the node says it runs is `registered_nodes.current_config_version`.
-- Only the newest version and the one the node runs are kept: a configuration
-- may hold a credential.
--
-- Forward-only and idempotent.

CREATE TABLE IF NOT EXISTS node_config_versions (
    node_id          UUID        NOT NULL REFERENCES registered_nodes (node_id) ON DELETE CASCADE,
    version          BIGINT      NOT NULL CHECK (version > 0),
    aegis_config     JSONB       NOT NULL,
    runtime_registry JSONB       NOT NULL,
    assigned_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    distributed_at   TIMESTAMPTZ,
    PRIMARY KEY (node_id, version)
);
