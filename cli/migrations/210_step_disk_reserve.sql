-- Migration 210: whether a server is short of disk space for workflow steps.
--
-- Its core writes it: true while the free space is under the reserve that
-- spec.node.resources.disk_reserve_gb names. A step is then given to another
-- server, or waits; the steps already there go on.
--
-- Forward-only, one new column with a default, and idempotent.

ALTER TABLE step_room_lent
    ADD COLUMN IF NOT EXISTS short_of_disk BOOLEAN NOT NULL DEFAULT false;
