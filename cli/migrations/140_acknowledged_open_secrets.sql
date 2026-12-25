-- Migration 140: the secrets of open steps a registration acknowledged
-- (AEGIS ADR-169, Update of 2026-12-24, item 7; zaru ITEM-1031)
--
-- A workflow version's list names each environment variable, as
-- <STATE>/<VARIABLE>, whose manifest value holds a secret reference in a
-- step that may reach any public host, once for each reference it holds, when
-- the person registering the version acknowledged its warning. Every registration replaces it. A run
-- keeps the list its version had when the run started. A version, and a
-- run, from before this migration has none, so an open step of it is given
-- no secret until the version is registered again.
--
-- Forward-only, new columns only, and idempotent.

ALTER TABLE workflows
    ADD COLUMN IF NOT EXISTS acknowledged_open_secrets TEXT[] NOT NULL DEFAULT '{}';

ALTER TABLE workflow_executions
    ADD COLUMN IF NOT EXISTS acknowledged_open_secrets TEXT[] NOT NULL DEFAULT '{}';
