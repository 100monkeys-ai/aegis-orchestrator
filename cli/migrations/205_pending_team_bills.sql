-- Copyright (c) 2026 100monkeys.ai
-- SPDX-License-Identifier: AGPL-3.0
--
-- Migration 205: the teams whose billing Stripe has not confirmed yet (AEGIS
-- ADR-111, DEC-111 clause 4).
--
-- The row is written in the transaction that stores a join or a removal and
-- the seat count it leaves, so no change of members is stored without its
-- bill being owed. It works as pending_vault_deletes does (migration 077): a
-- worker on any node claims rows with FOR UPDATE SKIP LOCKED, tells Stripe,
-- and removes the row only once Stripe confirms; a failure is retried with
-- backoff.
--
-- One row for a team: Stripe is told how the team is when it is told, so
-- changes that wait together need one bill. `id` changes with each of them; a
-- bill that ends removes the row only by the id it took.
--
-- No foreign key: what is owed for a team outlives the team, and the row
-- names whose it was.
--
-- Forward-only and idempotent: one new table. No existing row is changed: a
-- team's seats are billed after its next join or removal.

CREATE TABLE IF NOT EXISTS pending_team_bills (
    tenant_id       TEXT        PRIMARY KEY,
    owner_user_id   TEXT        NOT NULL,
    id              UUID        NOT NULL UNIQUE DEFAULT gen_random_uuid(),
    enqueued_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts        INTEGER     NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    claimed_by      TEXT        NULL,
    claimed_until   TIMESTAMPTZ NULL,
    last_error      TEXT        NULL
);

CREATE INDEX IF NOT EXISTS pending_team_bills_due
    ON pending_team_bills (next_attempt_at);
