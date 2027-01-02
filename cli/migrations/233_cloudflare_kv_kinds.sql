-- Migration 233: the kv_namespace and kv_entry kinds of the platform's
-- Cloudflare provider registration (AEGIS ADR-157 D11).
--
-- The `cloudflare` generator now also writes kv_namespace, a Workers KV
-- namespace by its title, and kv_entry, one key of a namespace and its value.
-- The kinds are added to the platform registration migration 074 seeded; the
-- kinds it has stay as they are, and no stored state changes. The tables give
-- the registration its next version (migration 232).
--
-- Forward-only and idempotent.

UPDATE provider_registrations
SET kinds = kinds || '[
        {"kind": "kv_namespace", "mode": "code", "tool": "execute", "generator": "cloudflare"},
        {"kind": "kv_entry",     "mode": "code", "tool": "execute", "generator": "cloudflare"}
    ]'::jsonb,
    updated_at = now()
WHERE tenant_id IS NULL
  AND name = 'cloudflare'
  AND NOT kinds @> '[{"kind": "kv_namespace"}]'::jsonb;
