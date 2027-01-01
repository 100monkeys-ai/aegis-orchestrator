-- Copyright (c) 2026 100monkeys.ai
-- SPDX-License-Identifier: AGPL-3.0
--
-- Migration 217: the id of each node's volumes' root on the local_host
-- storage (AEGIS ADR-047, Update of 2026-12-31).
--
-- The volumes' root of a node's default local_host storage holds a file with
-- an id. The same id is kept here, outside the storage, in one row for a node
-- and mount point: the node makes and removes things under the root only
-- while the two agree. A node's first start with no row takes the root as it
-- is and writes the row; `aegis node take-storage-root` replaces it.
--
-- Forward-only and idempotent: one new table. No existing row is changed.

CREATE TABLE IF NOT EXISTS storage_root_marks (
    node_id     TEXT        NOT NULL,
    mount_point TEXT        NOT NULL,
    root_id     UUID        NOT NULL,
    recorded_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (node_id, mount_point)
);
