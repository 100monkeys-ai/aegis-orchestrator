-- Migration 192: the work that mounts a volume (AEGIS ADR-032, Update of
-- 2026-12-23)
--
-- One row for each mount of a volume by an agent execution, a run's container
-- step or a harness child: written before the container is created, removed
-- when it is gone. While a row counts, its volume is not deleted. A row has
-- an id of its own because every step of a run is named by its run's id.
-- `counts_until` is the work's time limit plus ten minutes, by the database's
-- clock; NULL is work with no limit, whose row counts until the work ends.
--
-- Forward-only and lossless; safe to run again.

CREATE TABLE IF NOT EXISTS volume_mounts (
    id            UUID        PRIMARY KEY,
    volume_id     UUID        NOT NULL REFERENCES volumes(id) ON DELETE CASCADE,
    execution_id  UUID        NOT NULL,
    kind          TEXT        NOT NULL
        CHECK (kind IN ('agent_execution', 'container_step', 'harness_child')),
    mounted_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    counts_until  TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS volume_mounts_by_volume
    ON volume_mounts (volume_id);

CREATE INDEX IF NOT EXISTS volume_mounts_by_work
    ON volume_mounts (execution_id, kind);
