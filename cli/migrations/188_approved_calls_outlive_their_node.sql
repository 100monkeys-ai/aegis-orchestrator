-- Copyright (c) 2026 100monkeys.ai
-- SPDX-License-Identifier: AGPL-3.0
--
-- Migration 188: an approved call outlives the node that runs it
-- (aegis-architecture ITEM-373).
--
-- tool_approval_requests.run_until: until when the node that runs an approved
-- call holds it; that node moves it on while the call runs. Once it has
-- passed with no result and no error, another member takes the call up. NULL
-- for a call no node runs, and for every call decided before this migration:
-- nobody takes those up.
--
-- tool_approval_requests.run_started: whether a node ever began the call. An
-- apply that asks nobody is queued instead of run inside the worker's own
-- request: held until now and not begun, so the first member to look runs it.
--
-- host_state_host_applies.planned: every host an approved apply is for, on
-- each of its rows, so that a member that takes it up knows the hosts that
-- have none. Empty for any other apply.
--
-- Forward-only, idempotent and lossless: three added columns and an index.

ALTER TABLE tool_approval_requests
    ADD COLUMN IF NOT EXISTS run_until TIMESTAMPTZ NULL,
    ADD COLUMN IF NOT EXISTS run_started BOOLEAN NOT NULL DEFAULT false;

CREATE INDEX IF NOT EXISTS idx_tool_approval_requests_run_until
    ON tool_approval_requests (run_until)
    WHERE run_until IS NOT NULL AND result IS NULL AND error IS NULL;

ALTER TABLE host_state_host_applies
    ADD COLUMN IF NOT EXISTS planned TEXT[] NOT NULL DEFAULT '{}';
