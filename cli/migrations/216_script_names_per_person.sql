-- Migration 216: a saved script's name is unique for each person in a
-- workspace (ADR-110 §D7).
--
-- A person lists and opens only their own scripts, so a name is taken only by
-- their own active ones. Until now it was taken for everybody in the tenant.
--
-- Forward-only and idempotent. The new rule is looser than the old one, so
-- every stored row keeps it: no row is changed, moved or deleted.

CREATE UNIQUE INDEX IF NOT EXISTS scripts_owner_name_active
    ON scripts (tenant_id, created_by, name)
    WHERE deleted_at IS NULL;

DROP INDEX IF EXISTS scripts_tenant_name_active;
