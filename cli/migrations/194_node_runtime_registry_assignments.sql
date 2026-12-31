-- Migration 194: which runtime registry a node is assigned (ADR-061; zaru
-- ITEM-1469).
--
-- The assignment is a name. It was written into the node's runtime-registry
-- row of `config_layers`, whose payload is that node's runtime catalogue
-- (ADR-060), so assigning a name would have replaced the catalogue. It has
-- its own table instead, with one assignment a node. Nothing is copied: the
-- old write named columns that do not exist and never stored a row.
-- Forward-only and idempotent.

CREATE TABLE IF NOT EXISTS node_runtime_registry_assignments (
    node_id       UUID        PRIMARY KEY REFERENCES registered_nodes (node_id) ON DELETE CASCADE,
    registry_name TEXT        NOT NULL,
    assigned_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
