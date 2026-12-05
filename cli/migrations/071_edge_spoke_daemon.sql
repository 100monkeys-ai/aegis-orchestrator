-- Migration 071: the daemon a spoke runs (AEGIS ADR-157 D10).
--
-- A spoke a hub has bootstrapped, or a daemon host registered as a spoke of
-- a different hub so its daemon can be replaced over SSH, names the enrolled
-- edge daemon it runs. A hub never replaces its own daemon: a spoke's daemon
-- is never its hub.
--
-- Forward-only and idempotent.

ALTER TABLE edge_spokes ADD COLUMN IF NOT EXISTS daemon_node_id UUID;

CREATE INDEX IF NOT EXISTS idx_edge_spokes_daemon ON edge_spokes (daemon_node_id);
