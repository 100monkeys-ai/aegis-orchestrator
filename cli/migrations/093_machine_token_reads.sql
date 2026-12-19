-- Migration 093: the machine read's once-per-token guard (AEGIS ADR-164 W7,
-- W12).
--
-- An issued machine token reads each granted secret path and field once.
-- Each read inserts its `(token_jti, path, field)` before it reads the
-- vault; a conflict refuses the read as already made. The table is shared
-- by every core member, so a field read on one is refused on all the
-- others.
--
-- A row is kept until 60 seconds after its token expires (`expires_at`),
-- past which the token itself is refused as expired; the
-- `workload-identity-jti-gc` duty then deletes it.
--
-- The design placed this table in 092, which shipped with the exchange's
-- guard alone; it is a migration of its own here.
--
-- Forward-only, new objects only, and idempotent.

CREATE TABLE IF NOT EXISTS machine_token_reads (
    token_jti  TEXT        NOT NULL,
    path       TEXT        NOT NULL,
    field      TEXT        NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (token_jti, path, field)
);

CREATE INDEX IF NOT EXISTS machine_token_reads_expires_at
    ON machine_token_reads (expires_at);
