-- Migration 085: one receipt per usage report the orchestrator charged
--
-- `POST /v1/user/rate-limits/usage` (Zaru ADR-0064 D3) charges a person's
-- model usage into rate_limit_counters. A client retries a report it could
-- not see stored, under the report's `Idempotency-Key`, so the same report
-- can arrive more than once. The receipt is written in the charge's own
-- transaction: a report is charged exactly when its receipt is stored, and
-- a report whose receipt exists answers as stored without a second charge.
--
-- The scope is the counters' own (`scope_type`, `scope_id`), so one key
-- names one report of one person. Additive: no existing row changes.
CREATE TABLE IF NOT EXISTS usage_report_receipts (
    scope_type      TEXT        NOT NULL,
    scope_id        TEXT        NOT NULL,
    idempotency_key TEXT        NOT NULL,
    recorded_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (scope_type, scope_id, idempotency_key)
);
