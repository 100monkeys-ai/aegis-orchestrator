-- Migration 103: the states a workflow run has running (AEGIS ADR-015,
-- Update of 2026-12-19, `needs`, item 9).
--
-- A run whose states name `needs` runs several branches at once, so one
-- `current_state` no longer says what the run is doing.
-- workflow_executions.running_states holds the states entered and not yet
-- exited. The listener adds and removes one state at a time with one
-- statement each, so two states entered at once are both kept. A save that
-- ends the run empties it.
--
-- No backfill: a row written before this migration holds no running states,
-- which is what an ended run holds, and a running one gains its states as
-- the worker enters them.
--
-- Forward-only, additive and idempotent: running this again changes
-- nothing. No UPDATE or DELETE (pg_strict); nothing needs a session
-- (PgBouncer, transaction mode).

ALTER TABLE workflow_executions
    ADD COLUMN IF NOT EXISTS running_states TEXT[] NOT NULL DEFAULT '{}';
