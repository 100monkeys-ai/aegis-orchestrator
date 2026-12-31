-- Migration 180: the App and the installation of a connection that holds an
-- App's key (AEGIS ADR-157, the Update of 2026-12-30).
--
-- Two numbers the provider gives, neither of them a secret; the key is only in
-- the vault. NULL for every other connection.
--
-- No stored row changes. Forward-only and idempotent.

ALTER TABLE credential_bindings
    ADD COLUMN IF NOT EXISTS app_settings JSONB NULL;
