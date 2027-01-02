-- Migration 226: the container_application kind of the platform's Cloudflare
-- provider registration (AEGIS ADR-157 D11).
--
-- The `cloudflare` generator now also writes container_application: how many
-- instances a container application may run at once. The kind is added to the
-- platform registration migration 074 seeded; the kinds it has stay as they
-- are, and no stored state changes.
--
-- Forward-only and idempotent.

UPDATE provider_registrations
SET kinds = kinds || '[
        {"kind": "container_application", "mode": "code", "tool": "execute", "generator": "cloudflare"}
    ]'::jsonb,
    updated_at = now()
WHERE tenant_id IS NULL
  AND name = 'cloudflare'
  AND NOT kinds @> '[{"kind": "container_application"}]'::jsonb;
