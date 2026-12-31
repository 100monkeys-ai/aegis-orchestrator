-- Migration 177: the confirmed read tools of provider registrations
-- (AEGIS ADR-157 D11; aegis-architecture ITEM-522).
--
-- One row per yes of a person to the read tools of a registration that names
-- an own MCP server. covers_sha256 is the digest of what the yes covers: the
-- server, its address, the credential and each read tool with its arguments.
-- A row with ended_at stands no longer; a person has at most one standing row
-- per registration. A removed registration takes its rows with it; their
-- history is in admin_audit_log.
--
-- Forward-only and idempotent.

CREATE TABLE IF NOT EXISTS provider_read_confirmations (
    id               UUID        PRIMARY KEY,
    tenant_id        TEXT        NOT NULL,
    user_sub         TEXT        NOT NULL,
    registration_id  UUID        NOT NULL REFERENCES provider_registrations (id) ON DELETE CASCADE,
    registration     TEXT        NOT NULL,
    server           TEXT        NOT NULL,
    covers_sha256    TEXT        NOT NULL,
    approval_id      UUID        NOT NULL,
    confirmed_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    ended_at         TIMESTAMPTZ NULL,
    ended_by         TEXT        NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS provider_read_confirmations_standing
    ON provider_read_confirmations (registration_id, user_sub) WHERE ended_at IS NULL;

CREATE INDEX IF NOT EXISTS provider_read_confirmations_person
    ON provider_read_confirmations (tenant_id, user_sub) WHERE ended_at IS NULL;
