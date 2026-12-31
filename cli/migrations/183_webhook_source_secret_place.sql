-- Copyright (c) 2026 100monkeys.ai
-- SPDX-License-Identifier: AGPL-3.0
--
-- Migration 183: which place in the vault a webhook source's secret is kept
-- at (AEGIS ADR-157 D4; ADR-164, Update of 2026-12-10).
--
-- A source's secret was kept at webhooks/<name>. A source deleted and
-- registered again under its name used the same place, where the delete of
-- the old secret could still be owed. Each registration, and each new owner,
-- now has a place of its own, webhooks/<name>/<secret_id>. NULL: a source
-- stored before this migration, whose secret stays at webhooks/<name>.
--
-- Forward-only, idempotent and lossless: one nullable column. No secret is
-- moved or read.

ALTER TABLE webhook_sources ADD COLUMN IF NOT EXISTS secret_id UUID NULL;
