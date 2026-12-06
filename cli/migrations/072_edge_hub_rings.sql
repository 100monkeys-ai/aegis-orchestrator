-- Migration 072: hub rings that heal themselves (AEGIS ADR-157 Update R1 to R6).
--
-- A host may be a spoke of several hubs: one entry per (hub, daemon), so a
-- ring member is reachable from every other member's hub with its host key
-- pinned ahead of any failure. A hub is never a spoke of itself. This
-- supersedes migration 071's one spoke per daemon.
--
-- A tenant declares a ring: an ordered list of its hub edges. The ring's
-- healing state is one row per member (its last seen connection, whether the
-- ring counts it live, and the hub that reaches it now). Every change of a
-- member's hub is a move, kept in a digest chain per ring.
--
-- Forward-only and idempotent. No row is removed.

DROP INDEX IF EXISTS idx_edge_spokes_daemon;

CREATE UNIQUE INDEX IF NOT EXISTS idx_edge_spokes_hub_daemon
    ON edge_spokes (hub_node_id, daemon_node_id)
    WHERE daemon_node_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_edge_spokes_daemon_node ON edge_spokes (daemon_node_id)
    WHERE daemon_node_id IS NOT NULL;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint WHERE conname = 'edge_spokes_hub_is_not_its_daemon'
    ) THEN
        ALTER TABLE edge_spokes ADD CONSTRAINT edge_spokes_hub_is_not_its_daemon
            CHECK (daemon_node_id IS NULL OR daemon_node_id <> hub_node_id);
    END IF;
END
$$;

CREATE TABLE IF NOT EXISTS edge_hub_rings (
    id            UUID        PRIMARY KEY,
    tenant_id     TEXT        NOT NULL,
    name          TEXT        NOT NULL,
    members       UUID[]      NOT NULL CHECK (cardinality(members) >= 2),
    grace_seconds INTEGER     NOT NULL CHECK (grace_seconds >= 10),
    hold_seconds  INTEGER     NOT NULL,
    revision      BIGINT      NOT NULL DEFAULT 0,
    created_by    TEXT        NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, name),
    CHECK (hold_seconds > grace_seconds)
);

CREATE INDEX IF NOT EXISTS idx_edge_hub_rings_tenant ON edge_hub_rings (tenant_id);

CREATE TABLE IF NOT EXISTS edge_hub_ring_members (
    ring_id     UUID        NOT NULL REFERENCES edge_hub_rings (id) ON DELETE CASCADE,
    position    INTEGER     NOT NULL,
    node_id     UUID        NOT NULL,
    live        BOOLEAN     NOT NULL,
    settled     BOOLEAN     NOT NULL,
    changed_at  TIMESTAMPTZ NOT NULL,
    hub_node_id UUID,
    hub_since   TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (ring_id, node_id),
    UNIQUE (node_id),
    CHECK (hub_node_id IS NULL OR hub_node_id <> node_id)
);

CREATE TABLE IF NOT EXISTS edge_hub_ring_moves (
    seq          BIGSERIAL   PRIMARY KEY,
    ring_id      UUID        NOT NULL,
    tenant_id    TEXT        NOT NULL,
    ring_name    TEXT        NOT NULL,
    member       UUID        NOT NULL,
    from_hub     UUID,
    to_hub       UUID,
    reason       TEXT        NOT NULL,
    spoke_id     UUID,
    at           TIMESTAMPTZ NOT NULL,
    prev_digest  TEXT        NOT NULL,
    digest       TEXT        NOT NULL,
    CHECK (to_hub IS NULL OR to_hub <> member)
);

CREATE INDEX IF NOT EXISTS idx_edge_hub_ring_moves_ring ON edge_hub_ring_moves (ring_id, seq);
