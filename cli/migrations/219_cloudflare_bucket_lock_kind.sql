-- Migration 219: the r2_bucket_lock kind of the platform's Cloudflare provider
-- registration (AEGIS ADR-157 D11).
--
-- The `cloudflare` generator now also writes r2_bucket_lock: for how many days
-- an R2 bucket keeps every object from being overwritten or deleted. The kind
-- is added to the platform registration migration 074 seeded; the kinds it has
-- stay as they are, and no stored state changes.
--
-- Forward-only and idempotent.

UPDATE provider_registrations
SET kinds = kinds || '[
        {"kind": "r2_bucket_lock", "mode": "code", "tool": "execute", "generator": "cloudflare"}
    ]'::jsonb,
    updated_at = now()
WHERE tenant_id IS NULL
  AND name = 'cloudflare'
  AND NOT kinds @> '[{"kind": "r2_bucket_lock"}]'::jsonb;
