-- Migration 164: which of its workspace's secrets each edge host was sent
-- (AEGIS ADR-117, Update of 2026-12-23; zaru ITEM-907).
--
-- One row for each secret a machine was given, by its reference PATH#FIELD
-- and never by its value, with when it was first and last sent and the run it
-- was last sent for. It is written before the secret is sent. A row stays when
-- the machine is revoked: it says what to change when a machine is lost.
--
-- Forward-only and idempotent.

CREATE TABLE IF NOT EXISTS edge_secrets_sent (
    tenant_id     TEXT        NOT NULL,
    node_id       UUID        NOT NULL,
    name          TEXT        NOT NULL,
    first_sent_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_sent_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_run      TEXT,
    PRIMARY KEY (tenant_id, node_id, name)
);
