-- Copyright (c) 2026 100monkeys.ai
-- SPDX-License-Identifier: AGPL-3.0
--
-- Migration 184: the lease a starting run holds its idempotency key by
-- (AEGIS ADR-173, Update of 2026-12-23; zaru ITEM-1781).
--
-- `starting_execution_id` is the execution the key's run will be, saved with
-- the key before anything starts. `lease_until` is how long the call that
-- starts it holds the key without renewing it. NULL: a receipt stored before
-- this migration, which keeps its key for 24 hours.
--
-- Forward-only, idempotent and lossless: two nullable columns.

ALTER TABLE stimulus_receipts
    ADD COLUMN IF NOT EXISTS starting_execution_id UUID NULL,
    ADD COLUMN IF NOT EXISTS lease_until TIMESTAMPTZ NULL;
