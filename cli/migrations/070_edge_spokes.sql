-- Migration 070: spokes, hosts a hub edge reaches over SSH (AEGIS ADR-157 D10).
--
-- A spoke is an edge-model entry like an enrolled daemon (tags, labels), with
-- the hub edge that reaches it, its address, its SSH user, its pinned host key,
-- and the `path#field` of its SSH private key in the tenant's host-states
-- store. The key itself is never stored here.
--
-- Forward-only and idempotent.

CREATE TABLE IF NOT EXISTS edge_spokes (
    id          UUID        PRIMARY KEY,
    tenant_id   TEXT        NOT NULL,
    name        TEXT        NOT NULL,
    hub_node_id UUID        NOT NULL,
    address     TEXT        NOT NULL,
    port        INTEGER     NOT NULL CHECK (port BETWEEN 1 AND 65535),
    ssh_user    TEXT        NOT NULL,
    host_key    TEXT        NOT NULL,
    ssh_key     TEXT        NOT NULL,
    tags        TEXT[]      NOT NULL DEFAULT '{}',
    labels      JSONB       NOT NULL DEFAULT '{}'::jsonb,
    created_by  TEXT        NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, name)
);

CREATE INDEX IF NOT EXISTS idx_edge_spokes_tenant ON edge_spokes (tenant_id);
CREATE INDEX IF NOT EXISTS idx_edge_spokes_hub ON edge_spokes (hub_node_id);
