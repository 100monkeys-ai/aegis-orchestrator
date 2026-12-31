-- Copyright (c) 2026 100monkeys.ai
-- SPDX-License-Identifier: AGPL-3.0
--
-- Migration 182: until when a write may still come at a path whose vault
-- delete is owed (AEGIS ADR-164, Update of 2026-12-10).
--
-- A write whose answer did not come in time can be made by the vault later,
-- also after the delete. A row with late_until is kept until then: its path is
-- looked at again after each delete, and the row is removed only by a look
-- after that time which finds nothing. NULL: no write can come, and one
-- delete is enough, as before.
--
-- Forward-only, idempotent and lossless: one nullable column.

ALTER TABLE pending_vault_deletes ADD COLUMN IF NOT EXISTS late_until TIMESTAMPTZ NULL;
