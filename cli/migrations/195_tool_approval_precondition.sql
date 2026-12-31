-- Migration 195: the version a held call acts on (AEGIS ADR-151 P2).
--
-- {"argument": <name>, "value": <value>}: the version argument the call's
-- tool declares, and the value the stored call carries for it. Sealed as
-- `arguments` is, a JSON string in its JSONB column.
--
-- Nullable and not backfilled: a request stored before this, and one of a
-- tool that declares no version argument, has none.

ALTER TABLE tool_approval_requests ADD COLUMN IF NOT EXISTS precondition JSONB NULL;
