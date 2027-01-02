-- Migration 230: a provider registration has a version (ADR-157 D11).
--
-- version counts the writes of one registration: 1 when it is stored, one
-- more each time it is replaced. The card of an apply names it, and its yes
-- is for that version. A row written before this migration is version 1: how
-- often it was replaced until now is not known.
--
-- A later migration that changes a platform registration adds one to its
-- version too.
--
-- Forward-only, additive and idempotent: running this again changes nothing.
-- The default is a constant, so the table is not rewritten; no UPDATE or
-- DELETE (pg_strict); nothing needs a session (PgBouncer, transaction mode).

ALTER TABLE provider_registrations
    ADD COLUMN IF NOT EXISTS version INTEGER NOT NULL DEFAULT 1;
