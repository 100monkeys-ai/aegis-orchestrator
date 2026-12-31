-- Migration 178: when the secret of an own MCP server was last replaced
-- (AEGIS DEC-137 c10; aegis-architecture ITEM-522).
--
-- A person's yes to a server's read tools ends when its secret is replaced.
-- The time is stored before the new secret is, and holds nothing of it. NULL:
-- never replaced since this migration.
--
-- Forward-only and idempotent.

ALTER TABLE credential_bindings
    ADD COLUMN IF NOT EXISTS secret_replaced_at TIMESTAMPTZ;
