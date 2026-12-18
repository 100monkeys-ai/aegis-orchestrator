-- Migration 073: an API key acts in the workspace its owner chose for it
-- (AEGIS ADR-111's and ADR-093's entries of 2026-12-07; Zaru ADR-0071's
-- Update of the same date).
--
-- api_keys gains one column:
--   workspace_tenant_id  the tenant a call on the key acts in: its owner's
--                        own tenant, or a `t-{uuid}` team tenant the owner
--                        is an active member of (checked on every call;
--                        a key whose owner left is refused, never moved).
--                        Set at creation (`POST /v1/api-keys`, `workspace`,
--                        else the request's tenant) and changed by its
--                        owner (`PATCH /v1/api-keys/{id}`, `workspace`),
--                        which clears the key's profile unless one of the
--                        new workspace is named with it.
--
-- tenant_id keeps the owner's own tenant: the key's home tenant, which an
-- operator escalation binds to, never changed here.
--
-- Forward-only: every key stored before this migration is set to act in
-- its tenant_id, the tenant it acted in until now, so no key changes what
-- it reaches; nothing is dropped. Idempotent, like every migration after
-- 033: running it again over a migrated schema changes nothing.

ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS workspace_tenant_id TEXT NULL;
UPDATE api_keys SET workspace_tenant_id = tenant_id WHERE workspace_tenant_id IS NULL;
ALTER TABLE api_keys ALTER COLUMN workspace_tenant_id SET NOT NULL;
