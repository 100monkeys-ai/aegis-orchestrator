-- Migration 204: whether a server can run a container now (AEGIS ADR-152,
-- Update no-work-without-engine-2026-12-31; aegis-architecture ITEM-362).
--
-- A server whose container engine, FUSE daemon or file service is lost still
-- holds its lease and still lends its room, so steps went there and failed.
-- Its core sets `takes_steps` to false then, and to true once all of them
-- answer again; a core that starts sets it to true with what it lends. The
-- room stays lent, so a step only that server can hold waits and is not
-- refused.
--
-- Forward-only, one new column with a constant default, and idempotent. A
-- core that does not know the column places steps as before.

ALTER TABLE step_room_lent
    ADD COLUMN IF NOT EXISTS takes_steps BOOLEAN NOT NULL DEFAULT true;
