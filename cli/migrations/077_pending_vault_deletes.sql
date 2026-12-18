-- Copyright (c) 2026 100monkeys.ai
-- SPDX-License-Identifier: AGPL-3.0
--
-- A vault delete owed by a record that is gone (AEGIS ADR-164, Update of
-- 2026-12-10). The row is written in the same transaction that deletes the
-- owning record (a credential binding, a webhook source, a team, a deleted
-- tenant), so the record is never gone while its secret is not owed. A
-- worker on any node claims rows with FOR UPDATE SKIP LOCKED, deletes in
-- the vault (a missing entry is done), and removes the row only once the
-- vault confirms; a failure is retried with backoff.
--
-- `prefix` true: every entry under `path` (a team's or a tenant's whole
-- tree), else the one entry at `path`.
--
-- Forward-only and idempotent.

CREATE TABLE IF NOT EXISTS pending_vault_deletes (
    id              UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    mount           TEXT        NOT NULL,
    path            TEXT        NOT NULL,
    prefix          BOOLEAN     NOT NULL DEFAULT FALSE,
    enqueued_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts        INTEGER     NOT NULL DEFAULT 0,
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    claimed_by      TEXT        NULL,
    claimed_until   TIMESTAMPTZ NULL,
    last_error      TEXT        NULL,
    UNIQUE (mount, path, prefix)
);

CREATE INDEX IF NOT EXISTS pending_vault_deletes_due
    ON pending_vault_deletes (next_attempt_at);
