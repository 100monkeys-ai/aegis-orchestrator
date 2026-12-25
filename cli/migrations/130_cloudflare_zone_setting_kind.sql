-- Migration 130: the zone_setting kind of the platform's Cloudflare provider
-- registration (AEGIS ADR-157 D11).
--
-- The `cloudflare` generator now also writes zone_setting: one setting of a
-- zone, such as its encryption mode or Authenticated Origin Pulls. The kind is
-- added to the platform registration migration 074 seeded; the kinds it has
-- stay as they are, and no stored state changes.
--
-- Forward-only and idempotent.

UPDATE provider_registrations
SET kinds = kinds || '[
        {"kind": "zone_setting", "mode": "code", "tool": "execute", "generator": "cloudflare"}
    ]'::jsonb,
    updated_at = now()
WHERE tenant_id IS NULL
  AND name = 'cloudflare'
  AND NOT kinds @> '[{"kind": "zone_setting"}]'::jsonb;
