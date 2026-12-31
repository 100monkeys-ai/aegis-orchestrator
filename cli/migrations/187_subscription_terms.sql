-- Copyright (c) 2026 100monkeys.ai
-- SPDX-License-Identifier: AGPL-3.0
--
-- Migration 187: how a subscription is paid and the day it ends
-- (aegis-architecture ITEM-375).
--
-- `billing_interval` is `month` or `year`; NULL until Stripe has said it.
-- `ends_at` is the day a cancelled subscription ends; NULL for one that
-- renews.
--
-- Forward-only, idempotent and lossless: two nullable columns.

ALTER TABLE tenant_subscriptions
    ADD COLUMN IF NOT EXISTS billing_interval TEXT NULL,
    ADD COLUMN IF NOT EXISTS ends_at TIMESTAMPTZ NULL;
