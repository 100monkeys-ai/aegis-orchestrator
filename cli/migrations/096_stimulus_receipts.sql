-- Migration 096: stimulus_receipts, the stimulus router's idempotency keys
-- (AEGIS ADR-021, POST /v1/stimuli, the contract agreed with Carbon Forge
-- ADR-0216 D2 on 2026-12-16).
--
-- A key is accepted once per (tenant, source, key) for 24 hours. The row is
-- written before the run starts (workflow_execution_id NULL) and completed
-- with the run's id once it has started, so a repeat answers the first run
-- and a repeat that arrives while the first is still starting is refused.
-- A row older than 24 hours no longer holds its key: the router replaces it.
--
-- Forward-only, additive and idempotent: running this again changes
-- nothing. A tenant's rows go with the tenant.

CREATE TABLE IF NOT EXISTS stimulus_receipts (
    tenant_id             TEXT        NOT NULL,
    source                TEXT        NOT NULL,
    idempotency_key       TEXT        NOT NULL,
    stimulus_id           UUID        NOT NULL,
    workflow_execution_id TEXT,
    received_at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, source, idempotency_key)
);

CREATE INDEX IF NOT EXISTS idx_stimulus_receipts_received_at
    ON stimulus_receipts (received_at);
