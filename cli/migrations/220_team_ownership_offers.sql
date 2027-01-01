-- Copyright (c) 2026 100monkeys.ai
-- SPDX-License-Identifier: AGPL-3.0
--
-- Migration 220: a team's Owner offers it to another member (AEGIS ADR-111,
-- Update ownership-transfer-2026-12-31; DEC-111 clause 11).
--
-- An offer is kept after it ended, with how it ended, so that the Owner sees
-- it. A team has one that waits at a time. An offer ends with its team.
--
-- pending_team_bills gains who owned the team before: what they paid for it
-- ends at Stripe with the same row that bills the new Owner. Several
-- handovers that wait together name everybody the team left.
--
-- Forward-only and idempotent: one new table, one new column with a default.
-- No existing row changes its meaning.

CREATE TABLE IF NOT EXISTS team_ownership_offers (
    id           UUID        PRIMARY KEY,
    team_id      UUID        NOT NULL REFERENCES teams(id) ON DELETE CASCADE,
    from_user_id TEXT        NOT NULL,
    to_user_id   TEXT        NOT NULL,
    status       TEXT        NOT NULL,
    offered_at   TIMESTAMPTZ NOT NULL,
    expires_at   TIMESTAMPTZ NOT NULL,
    closed_at    TIMESTAMPTZ NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS team_ownership_offers_one_waits
    ON team_ownership_offers (team_id) WHERE status = 'pending';

CREATE INDEX IF NOT EXISTS team_ownership_offers_of_team
    ON team_ownership_offers (team_id, offered_at DESC);

ALTER TABLE pending_team_bills
    ADD COLUMN IF NOT EXISTS former_owners TEXT[] NOT NULL DEFAULT '{}';
