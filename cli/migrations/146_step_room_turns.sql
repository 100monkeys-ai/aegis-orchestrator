-- Migration 146: whose turn it is for room on a server (AEGIS ADR-152,
-- Update steps-by-size-2026-12-23; aegis-architecture ITEM-473).
--
-- A step that waits for room (`step_room`, migration 128) no longer goes by
-- `asked_at` alone: the customer whose steps hold the least room goes first.
-- `step_room_turn` remembers, for each customer that was given room in the
-- last day, when that last was, and when a step of it last went ahead of
-- others because it had waited long. A customer is a workspace, or, where a
-- person owns it, that person's own workspace.
--
-- The line reads the owner of each waiting step's team by `teams.tenant_id`,
-- which had no index.
--
-- Forward-only and idempotent; no stored row is changed.

CREATE TABLE IF NOT EXISTS step_room_turn (
    customer  TEXT        PRIMARY KEY,
    given_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    early_at  TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_teams_tenant_id ON teams(tenant_id);
